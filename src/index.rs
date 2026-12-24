use crate::boot_metadata::{PropMeta, parse_metadata_json};
use crate::model::{
    ActiveStarters, BeanDef, BeanGraphEdge, EventKind, FileFacts, InjectionSite,
    ResolvedBeanTarget, SpringProjectModel, WiringStatus,
};
use crate::parser_config::{is_spring_config_path, parse_config_file};
use crate::parser_java::parse_jvm_source;
use crate::parser_xml::{is_non_spring_xml_path, parse_spring_xml};
use crate::text_util::{normalize_relaxed_key, path_within_root, profile_expression_matches};
use openidea_plugin::indexing::{Alias, Anchor, Document as IndexDoc, Edges};
use openidea_plugin::{DependencyNode, Position, Project, Range, TextQuery, host};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

const MAX_CONFIG_XML_PER_GLOB: u32 = 400;
const MAX_MAIN_JVM_PER_GLOB: u32 = 2500;
const MAX_FALLBACK_JVM_PER_GLOB: u32 = 1500;
const MAX_TOTAL_SCAN_FILES: usize = 4000;
const MAX_SCAN_FILE_BYTES: usize = 512 * 1024;
const MAX_METADATA_FILE_BYTES: usize = 2 * 1024 * 1024;
const MAX_PARSE_BYTES: usize = 1024 * 1024;
const MAX_EMPTY_FILE_HASHES: usize = 20_000;
const MAX_SCAN_DURATION_MS: u64 = 12_000;
const CALL_BUDGET_MARGIN_MS: u32 = 350;

pub(crate) fn is_call_budget_low() -> bool {
    let budget = host::call_budget();
    budget.interrupt_ms <= CALL_BUDGET_MARGIN_MS
        || budget.answer_ms.is_some_and(|ms| ms <= CALL_BUDGET_MARGIN_MS)
}

fn bean_graph_signature_changed(old: Option<&FileFacts>, new: Option<&FileFacts>) -> bool {
    let old_beans = old.map_or(&[][..], |f| f.beans.as_slice());
    let new_beans = new.map_or(&[][..], |f| f.beans.as_slice());
    if old_beans.len() != new_beans.len() {
        return true;
    }
    for (a, b) in old_beans.iter().zip(new_beans.iter()) {
        if a.id != b.id
            || a.name != b.name
            || a.class_name != b.class_name
            || a.class_fqn != b.class_fqn
            || a.interfaces != b.interfaces
            || a.superclass != b.superclass
            || a.is_primary != b.is_primary
            || a.profiles != b.profiles
            || a.qualifiers.len() != b.qualifiers.len()
            || a.qualifiers
                .iter()
                .zip(b.qualifiers.iter())
                .any(|((qa, _), (qb, _))| qa != qb)
        {
            return true;
        }
    }

    let old_injs = old.map_or(&[][..], |f| f.injections.as_slice());
    let new_injs = new.map_or(&[][..], |f| f.injections.as_slice());
    if old_injs.len() != new_injs.len() {
        return true;
    }
    for (a, b) in old_injs.iter().zip(new_injs.iter()) {
        if a.owner_bean != b.owner_bean
            || a.owner_class != b.owner_class
            || a.target_type != b.target_type
            || a.field_or_param_name != b.field_or_param_name
            || a.qualifier.as_ref().map(|(q, _)| q.as_str())
                != b.qualifier.as_ref().map(|(q, _)| q.as_str())
            || a.required != b.required
            || a.is_collection_or_provider != b.is_collection_or_provider
        {
            return true;
        }
    }
    false
}

pub fn content_hash(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in text.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

#[derive(Default)]
pub struct ProjectCache {
    pub projects: BTreeMap<String, SpringProjectModel>,
}

impl ProjectCache {
    pub fn get_or_init(&mut self, root: &str) -> &mut SpringProjectModel {
        self.projects
            .entry(root.to_owned())
            .or_insert_with(|| SpringProjectModel {
                root: root.to_owned(),
                ..SpringProjectModel::default()
            })
    }

    pub fn insert_file_facts(&mut self, root: &str, path: &str, hash: u64, facts: FileFacts) {
        let model = self.get_or_init(root);
        let new_non_empty = (!facts.is_empty()).then_some(&facts);
        let old = model.files.get(path);
        if bean_graph_signature_changed(old, new_non_empty) {
            model.graph_dirty = true;
        }
        if old.and_then(|f| f.config_file.as_ref())
            != new_non_empty.and_then(|f| f.config_file.as_ref())
        {
            model.config_rev = model.config_rev.wrapping_add(1);
        }
        if old.map(|f| f.config_prop_classes.as_slice())
            != new_non_empty.map(|f| f.config_prop_classes.as_slice())
        {
            model.metadata_rev = model.metadata_rev.wrapping_add(1);
        }
        if facts.is_empty() {
            if model.file_hashes.len() < MAX_EMPTY_FILE_HASHES
                || model.file_hashes.contains_key(path)
            {
                model.file_hashes.insert(path.to_owned(), hash);
            }
            model.files.remove(path);
        } else {
            model.file_hashes.insert(path.to_owned(), hash);
            model.files.insert(path.to_owned(), facts);
        }
    }

    pub fn update_file_lazy(&mut self, root: &str, path: &str, language: &str, text: &str) {
        if !should_index_path(path) {
            return;
        }
        let hash = content_hash(text);
        if let Some(model) = self.projects.get(root)
            && model.file_hashes.get(path) == Some(&hash)
        {
            return;
        }
        let facts = parse_file(path, language, text);
        self.insert_file_facts(root, path, hash, facts);
    }

    pub fn invalidate_file_path(&mut self, root: &str, path: &str) {
        if let Some(model) = self.projects.get_mut(root) {
            if model.files.is_empty() && model.file_hashes.is_empty() {
                return;
            }
            let mut removed = model.files.remove(path);
            let removed_hash = model.file_hashes.remove(path).is_some();
            if removed.is_none() && !removed_hash {
                let clean_root = root.trim_end_matches('/');
                if let Some(rel) = path
                    .strip_prefix(clean_root)
                    .and_then(|s| s.strip_prefix('/'))
                {
                    removed = model.files.remove(rel);
                    let _ = model.file_hashes.remove(rel);
                } else if !clean_root.is_empty() && !path.starts_with('/') {
                    let abs = format!("{clean_root}/{path}");
                    removed = model.files.remove(&abs);
                    let _ = model.file_hashes.remove(&abs);
                }
            }
            if let Some(old) = removed {
                if !old.beans.is_empty() || !old.injections.is_empty() {
                    model.graph_dirty = true;
                }
                if old.config_file.is_some() {
                    model.config_rev = model.config_rev.wrapping_add(1);
                    model.config_bootstrapped = false;
                }
                if !old.config_prop_classes.is_empty() {
                    model.metadata_rev = model.metadata_rev.wrapping_add(1);
                }
            } else if is_spring_config_path(path) {
                model.config_bootstrapped = false;
            }
        }
    }

    pub fn remove_file_lazy(&mut self, root: &str, path: &str) {
        self.invalidate_file_path(root, path);
    }

    fn rebuild_custom_metadata(model: &mut SpringProjectModel) {
        let mut merged: BTreeMap<String, crate::boot_metadata::PropMeta> = BTreeMap::new();
        for props in model.custom_metadata_files.values() {
            for prop in props {
                merged.insert(prop.name.clone(), prop.clone());
            }
        }
        model.custom_metadata = merged.into_values().collect();
        model.metadata_rev = model.metadata_rev.wrapping_add(1);
    }

    pub fn upsert_custom_metadata_file(
        &mut self,
        root: &str,
        path: &str,
        props: Vec<crate::boot_metadata::PropMeta>,
    ) {
        let model = self.get_or_init(root);
        if props.is_empty() {
            if model.custom_metadata_files.remove(path).is_some() {
                Self::rebuild_custom_metadata(model);
            }
            return;
        }
        model.custom_metadata_files.insert(path.to_owned(), props);
        Self::rebuild_custom_metadata(model);
    }

    pub fn remove_custom_metadata_file(&mut self, root: &str, path: &str) {
        if let Some(model) = self.projects.get_mut(root) {
            let mut removed = model.custom_metadata_files.remove(path).is_some();
            if !removed {
                let clean_root = root.trim_end_matches('/');
                if let Some(rel) = path
                    .strip_prefix(clean_root)
                    .and_then(|s| s.strip_prefix('/'))
                {
                    removed = model.custom_metadata_files.remove(rel).is_some();
                } else if !clean_root.is_empty() && !path.starts_with('/') {
                    let abs = format!("{clean_root}/{path}");
                    removed = model.custom_metadata_files.remove(&abs).is_some();
                }
            }
            if removed {
                Self::rebuild_custom_metadata(model);
            }
        }
    }

    pub fn update_file(
        &mut self,
        root: &str,
        path: &str,
        language: &str,
        text: &str,
        active_profile: Option<&str>,
    ) {
        self.update_file_lazy(root, path, language, text);
        if let Some(model) = self.projects.get_mut(root) {
            model.ensure_bean_graph(active_profile);
        }
    }

    pub fn remove_file(&mut self, root: &str, path: &str, active_profile: Option<&str>) {
        self.remove_file_lazy(root, path);
        if let Some(model) = self.projects.get_mut(root) {
            model.ensure_bean_graph(active_profile);
        }
    }

    pub fn resolve_root_for_doc(&self, doc_path: &str) -> String {
        self.projects
            .keys()
            .filter(|r| path_within_root(r, doc_path))
            .max_by_key(|r| r.len())
            .cloned()
            .unwrap_or_else(|| {
                doc_path
                    .rsplit_once(['/', '\\'])
                    .map(|(dir, _)| dir.to_owned())
                    .unwrap_or_else(|| "/".to_owned())
            })
    }

    pub fn model_for_doc(
        &mut self,
        doc_path: &str,
        doc_lang: &str,
        doc_text: &str,
        _active_profile: Option<&str>,
    ) -> Option<&SpringProjectModel> {
        if !should_index_path(doc_path) {
            return None;
        }
        let root = self.resolve_root_for_doc(doc_path);
        self.update_file_lazy(&root, doc_path, doc_lang, doc_text);
        self.projects.get(&root)
    }

    pub fn model_for_doc_with_graph(
        &mut self,
        doc_path: &str,
        doc_lang: &str,
        doc_text: &str,
        active_profile: Option<&str>,
    ) -> Option<&SpringProjectModel> {
        if !should_index_path(doc_path) {
            return None;
        }
        let root = self.resolve_root_for_doc(doc_path);
        self.update_file_lazy(&root, doc_path, doc_lang, doc_text);
        let model = self.projects.get_mut(&root)?;
        if model
            .files
            .get(doc_path)
            .is_some_and(|f| !f.beans.is_empty())
        {
            model.ensure_bean_graph(active_profile);
        }
        self.projects.get(&root)
    }
}

pub fn is_spring_metadata_filename(path: &str) -> bool {
    let base = path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path);
    matches!(
        base,
        "spring.factories"
            | "org.springframework.boot.autoconfigure.AutoConfiguration.imports"
            | "spring-configuration-metadata.json"
            | "additional-spring-configuration-metadata.json"
    )
}

pub fn is_spring_metadata_json_filename(path: &str) -> bool {
    let base = path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path);
    matches!(
        base,
        "spring-configuration-metadata.json" | "additional-spring-configuration-metadata.json"
    )
}

pub fn should_index_path(path: &str) -> bool {
    if is_ignored_build_path(path) {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".java") || lower.ends_with(".kt") || lower.ends_with(".kts") {
        return true;
    }
    if lower.ends_with(".xml") {
        return !is_non_spring_xml_path(path);
    }
    is_spring_config_path(path)
}

pub fn detect_language_from_path(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".kt") || lower.ends_with(".kts") {
        "kotlin"
    } else if lower.ends_with(".java") {
        "java"
    } else if lower.ends_with(".xml") {
        "xml"
    } else if lower.ends_with(".properties") {
        "properties"
    } else {
        "yaml"
    }
}

pub fn parse_file(path: &str, language: &str, text: &str) -> FileFacts {
    let lang = if language.is_empty() {
        detect_language_from_path(path)
    } else {
        language
    };
    if text.len() > MAX_PARSE_BYTES {
        return FileFacts {
            path: path.to_owned(),
            language: lang.to_owned(),
            is_kotlin: lang == "kotlin" || path.ends_with(".kt") || path.ends_with(".kts"),
            ..FileFacts::default()
        };
    }
    if is_spring_config_path(path) || matches!(lang, "yaml" | "yml" | "properties") {
        let cf = parse_config_file(path, text);
        let mut facts = FileFacts {
            path: path.to_owned(),
            language: lang.to_owned(),
            ..FileFacts::default()
        };
        for e in &cf.entries {
            for ph in &e.placeholders {
                facts.value_sites.push(crate::model::ValueExprSite {
                    raw: format!("${{{}}}", ph.key),
                    prop_key: Some(ph.key.clone()),
                    default_value: ph.default_value.clone(),
                    is_spel: false,
                    is_conditional_on_property: false,
                    file: path.to_owned(),
                    key_range: ph.key_range,
                    full_range: ph.full_range,
                    line: ph.key_range.start.line,
                });
            }
        }
        for (target, range) in &cf.imports {
            facts.link_targets.push(crate::model::LinkTargetSite {
                raw_target: target.clone(),
                range: *range,
                file: path.to_owned(),
            });
        }
        facts.config_file = Some(cf);
        facts
    } else if lang == "xml" || path.ends_with(".xml") {
        parse_spring_xml(path, text)
    } else {
        parse_jvm_source(path, lang, text)
    }
}

fn find_files_globs(project: &Project, globs: &[&str], limit: u32) -> (Vec<String>, bool) {
    let mut seen = BTreeSet::new();
    let mut hit_limit = false;
    for &g in globs {
        if let Ok(found) = project.find_files(g, limit) {
            if found.len() >= limit as usize {
                hit_limit = true;
            }
            for p in found {
                if !is_ignored_build_path(&p) {
                    seen.insert(p);
                }
            }
        }
    }
    (seen.into_iter().collect(), hit_limit)
}

fn find_config_files(project: &Project, limit: u32) -> (Vec<String>, bool) {
    #[cfg(target_arch = "wasm32")]
    let globs: &[&str] = &["**/{application,bootstrap}*.{yml,yaml,properties}"];
    #[cfg(not(target_arch = "wasm32"))]
    let globs: &[&str] = &[
        "**/application*.yml",
        "**/application*.yaml",
        "**/application*.properties",
        "**/bootstrap*.yml",
        "**/bootstrap*.yaml",
        "**/bootstrap*.properties",
    ];
    find_files_globs(project, globs, limit)
}

fn find_spring_xml_files(project: &Project, limit: u32) -> (Vec<String>, bool) {
    #[cfg(target_arch = "wasm32")]
    let globs: &[&str] = &["**/*{Context,context,beans}*.xml"];
    #[cfg(not(target_arch = "wasm32"))]
    let globs: &[&str] = &["**/*Context*.xml", "**/*context*.xml", "**/*beans*.xml"];
    find_files_globs(project, globs, limit)
}

fn find_metadata_files(project: &Project, limit: u32) -> Vec<String> {
    #[cfg(target_arch = "wasm32")]
    let globs: &[&str] = &["**/META-INF/{spring,additional-spring}-configuration-metadata.json"];
    #[cfg(not(target_arch = "wasm32"))]
    let globs: &[&str] = &[
        "**/META-INF/spring-configuration-metadata.json",
        "**/META-INF/additional-spring-configuration-metadata.json",
    ];
    find_files_globs(project, globs, limit).0
}

/// Fast Tier-1 bootstrap for editor providers: reads only Spring Boot config files (`application*`/`bootstrap*`)
/// without scanning 100k+ JVM files in the workspace.
pub fn bootstrap_config_files(cache: &mut ProjectCache, project: &Project) {
    let Ok(root) = project.root() else {
        return;
    };
    if cache
        .projects
        .get(&root)
        .is_some_and(|m| m.scanned || m.config_bootstrapped)
    {
        return;
    }
    let (cfg_paths, _) = find_config_files(project, 64);
    for p in cfg_paths {
        if !is_spring_config_path(&p) {
            continue;
        }
        let already = cache
            .projects
            .get(&root)
            .is_some_and(|m| m.file_hashes.contains_key(&p));
        if already {
            continue;
        }
        if let Ok(text) = project.read_file(&p)
            && text.len() <= 256 * 1024
        {
            let lang = detect_language_from_path(&p);
            let hash = content_hash(&text);
            let parsed = parse_file(&p, lang, &text);
            cache.insert_file_facts(&root, &p, hash, parsed);
        }
    }
    let model = cache.get_or_init(&root);
    model.config_bootstrapped = true;
}

pub fn scan_project(
    cache: &mut ProjectCache,
    project: &Project,
    _active_profile: Option<&str>,
    show_task: bool,
    force: bool,
) {
    let Ok(root) = project.root() else {
        return;
    };
    if is_call_budget_low() {
        let model = cache.get_or_init(&root);
        model.scan_partial = true;
        return;
    }
    let already_scanned = cache.projects.get(&root).is_some_and(|m| m.scanned);
    let task = if show_task || !already_scanned {
        Some(host::begin_task("Indexing Spring project…", true))
    } else {
        None
    };
    let scan_started = Instant::now();

    let mut candidate_paths = BTreeSet::new();
    let mut truncated = false;

    let (cfg_paths, cfg_hit) = find_config_files(project, MAX_CONFIG_XML_PER_GLOB);
    truncated |= cfg_hit;
    for p in cfg_paths {
        candidate_paths.insert(p);
    }

    if let Some(t) = &task
        && t.is_cancelled()
    {
        return;
    }
    if is_call_budget_low() {
        let model = cache.get_or_init(&root);
        model.scan_partial = true;
        return;
    }

    let (xml_paths, xml_hit) = find_spring_xml_files(project, MAX_CONFIG_XML_PER_GLOB);
    truncated |= xml_hit;
    for p in xml_paths {
        if !is_non_spring_xml_path(&p) {
            candidate_paths.insert(p);
        }
    }

    if let Some(t) = &task
        && t.is_cancelled()
    {
        return;
    }
    if is_call_budget_low() {
        let model = cache.get_or_init(&root);
        model.scan_partial = true;
        return;
    }

    let search_query = TextQuery {
        pattern: r"@(SpringBootApplication|Component|Service|Repository|Controller|RestController|Configuration|ConfigurationProperties|FeignClient|HttpExchange|Entity|Scheduled|EventListener|Query|NativeQuery)\b|RouterFunction|extends\s+[A-Za-z0-9_.]*Repository\b".to_owned(),
        regex: true,
        case_sensitive: true,
        whole_word: false,
        include: vec!["**/*.java".to_owned(), "**/*.kt".to_owned()],
        exclude: vec![
            "**/target/**".to_owned(),
            "**/build/**".to_owned(),
            "**/.git/**".to_owned(),
            "**/node_modules/**".to_owned(),
            "**/.idea/**".to_owned(),
            "**/.gradle/**".to_owned(),
            "**/.mvn/**".to_owned(),
            "**/out/**".to_owned(),
            "**/dist/**".to_owned(),
            "**/generated/**".to_owned(),
            "**/generated-sources/**".to_owned(),
            "**/generated-test-sources/**".to_owned(),
        ],
    };

    let mut used_search_text = false;
    if let Ok(search_res) = project.search_text(&search_query, 10_000) {
        if search_res.limit_hit {
            truncated = true;
        }
        #[cfg(target_arch = "wasm32")]
        {
            used_search_text = true;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if !search_res.matches.is_empty() {
            used_search_text = true;
        }
        for m in search_res.matches {
            if candidate_paths.len() >= MAX_TOTAL_SCAN_FILES {
                truncated = true;
                break;
            }
            if !is_ignored_build_path(&m.location.path) {
                candidate_paths.insert(m.location.path);
            }
        }
    }

    if !used_search_text {
        #[cfg(target_arch = "wasm32")]
        let jvm_tiers: &[(&str, u32)] = &[
            ("**/src/main/**/*.{java,kt}", MAX_MAIN_JVM_PER_GLOB),
            ("**/*.{java,kt}", MAX_FALLBACK_JVM_PER_GLOB),
        ];
        #[cfg(not(target_arch = "wasm32"))]
        let jvm_tiers: &[(&str, u32)] = &[
            ("**/src/main/**/*.java", MAX_MAIN_JVM_PER_GLOB),
            ("**/src/main/**/*.kt", MAX_MAIN_JVM_PER_GLOB),
            ("**/*.java", MAX_FALLBACK_JVM_PER_GLOB),
            ("**/*.kt", MAX_FALLBACK_JVM_PER_GLOB),
        ];

        for &(g, limit) in jvm_tiers {
            if candidate_paths.len() >= MAX_TOTAL_SCAN_FILES {
                truncated = true;
                break;
            }
            if let Some(t) = &task
                && t.is_cancelled()
            {
                return;
            }
            if let Ok(found) = project.find_files(g, limit) {
                if found.len() >= limit as usize {
                    truncated = true;
                }
                for p in found {
                    if !is_ignored_build_path(&p) {
                        candidate_paths.insert(p);
                        if candidate_paths.len() >= MAX_TOTAL_SCAN_FILES {
                            truncated = true;
                            break;
                        }
                    }
                }
            }
        }
    }

    let total = candidate_paths.len() as u32;
    let mut new_files: BTreeMap<String, FileFacts> = BTreeMap::new();
    let mut new_hashes = HashMap::new();
    let mut scan_partial = false;
    for (idx_i, p) in candidate_paths.iter().enumerate() {
        if idx_i % 16 == 0 {
            if let Some(t) = &task
                && t.is_cancelled()
            {
                let model = cache.get_or_init(&root);
                for (fp, facts) in new_files {
                    if !facts.is_empty() {
                        model.files.insert(fp, facts);
                    }
                }
                for (hp, h) in new_hashes {
                    if model.file_hashes.len() < MAX_EMPTY_FILE_HASHES
                        || model.file_hashes.contains_key(&hp)
                    {
                        model.file_hashes.insert(hp, h);
                    }
                }
                model.scanned = false;
                model.graph_dirty = true;
                return;
            }
            if scan_started.elapsed() >= Duration::from_millis(MAX_SCAN_DURATION_MS)
                || is_call_budget_low()
            {
                scan_partial = true;
                truncated = true;
                break;
            }
        }
        if let Some(t) = &task
            && idx_i % 25 == 0
        {
            t.report(idx_i as u32, Some(total), Some(p));
        }
        if !force
            && cache
                .projects
                .get(&root)
                .is_some_and(|model| model.file_hashes.contains_key(p))
        {
            continue;
        }
        if let Ok(text) = project.read_file(p)
            && text.len() <= MAX_SCAN_FILE_BYTES
        {
            let lang = detect_language_from_path(p);
            new_hashes.insert(p.clone(), content_hash(&text));
            let parsed = parse_file(p, lang, &text);
            if !parsed.is_empty() {
                new_files.insert(p.clone(), parsed);
            }
        }
    }

    if let Some(t) = &task
        && t.is_cancelled()
    {
        return;
    }
    let (starters, custom_metadata_files) = if scan_partial || is_call_budget_low() {
        scan_partial = true;
        truncated = true;
        let existing_starters = cache
            .projects
            .get(&root)
            .map(|m| m.starters.clone())
            .unwrap_or_default();
        let existing_meta = cache
            .projects
            .get(&root)
            .map(|m| m.custom_metadata_files.clone())
            .unwrap_or_default();
        (existing_starters, existing_meta)
    } else {
        let starters = detect_starters(project);
        if let Some(t) = &task
            && t.is_cancelled()
        {
            return;
        }
        let custom_metadata_files = if is_call_budget_low() {
            scan_partial = true;
            truncated = true;
            cache
                .projects
                .get(&root)
                .map(|m| m.custom_metadata_files.clone())
                .unwrap_or_default()
        } else {
            load_project_metadata_files(project)
        };
        (starters, custom_metadata_files)
    };
    let generation = project.generation().ok();

    let model = cache.get_or_init(&root);
    if force {
        model.files.clear();
        model.file_hashes.clear();
    } else if !truncated {
        model.files.retain(|path, _| candidate_paths.contains(path));
        model
            .file_hashes
            .retain(|path, _| candidate_paths.contains(path));
    }
    model.files.extend(new_files);
    for (hp, h) in new_hashes {
        if model.file_hashes.len() < MAX_EMPTY_FILE_HASHES
            || model.file_hashes.contains_key(&hp)
            || model.files.contains_key(&hp)
        {
            model.file_hashes.insert(hp, h);
        }
    }
    model.starters = starters;
    model.custom_metadata_files = custom_metadata_files;
    ProjectCache::rebuild_custom_metadata(model);
    model.scanned = true;
    model.config_bootstrapped = true;
    model.scan_partial = scan_partial || truncated;
    model.last_generation = generation;
    model.graph_dirty = true;
    model.config_rev = model.config_rev.wrapping_add(1);

    if let Some(t) = &task {
        t.report(total, Some(total), Some("Spring index ready"));
    }
}

pub(crate) fn is_ignored_build_path(path: &str) -> bool {
    let norm = if path.contains('\\') {
        std::borrow::Cow::Owned(path.replace('\\', "/"))
    } else {
        std::borrow::Cow::Borrowed(path)
    };
    let s = norm.as_ref();
    s.contains("/target/")
        || s.contains("/build/")
        || s.contains("/.git/")
        || s.contains("/node_modules/")
        || s.contains("/.idea/")
        || s.contains("/.gradle/")
        || s.contains("/.mvn/")
        || s.contains("/out/")
        || s.contains("/dist/")
        || s.contains("/generated/")
        || s.contains("/generated-sources/")
        || s.contains("/generated-test-sources/")
}

pub fn detect_starters(project: &Project) -> ActiveStarters {
    let mut s = ActiveStarters::default();
    if let Ok(nodes) = project.build_dependencies(None)
        && !nodes.is_empty()
    {
        apply_dependency_nodes(&mut s, &nodes);
        return s;
    }
    // Fallback lightweight pom.xml / build.gradle inspection when build analyzer hasn't synced yet
    for build_file in ["pom.xml", "build.gradle", "build.gradle.kts"] {
        if let Ok(text) = project.read_file(build_file) {
            apply_build_text_heuristics(&mut s, &text);
        }
    }
    s
}

pub fn apply_dependency_nodes(s: &mut ActiveStarters, nodes: &[DependencyNode]) {
    for n in nodes {
        let g = n.group.as_str();
        let a = n.artifact.as_str();
        if g == "org.springframework.boot"
            && s.spring_boot_version.is_none()
            && !n.version.is_empty()
        {
            s.spring_boot_version = Some(n.version.clone());
        }
        if a.contains("spring-boot-starter-webflux") {
            s.webflux = true;
        } else if a.contains("spring-boot-starter-web") || a == "spring-webmvc" {
            s.web = true;
        }
        if a.contains("spring-boot-starter-data-jpa") || a == "spring-data-jpa" {
            s.data_jpa = true;
        }
        if a.contains("spring-boot-starter-data-jdbc") {
            s.data_jdbc = true;
        }
        if a.contains("spring-boot-starter-data-mongodb") {
            s.data_mongo = true;
        }
        if a.contains("spring-boot-starter-data-r2dbc") {
            s.data_r2dbc = true;
        }
        if a.contains("spring-boot-starter-security") || a == "spring-security-core" {
            s.security = true;
        }
        if a.contains("spring-boot-starter-actuator") {
            s.actuator = true;
        }
        if a.contains("spring-boot-starter-validation") {
            s.validation = true;
        }
        if a.contains("spring-boot-starter-data-redis") {
            s.redis = true;
        }
        if a.contains("spring-kafka") {
            s.kafka = true;
        }
        if a.contains("spring-boot-starter-amqp") {
            s.amqp = true;
        }
        if a.contains("openfeign") {
            s.feign = true;
        }
        if g == "org.springframework.cloud" {
            s.cloud = true;
        }
        if a.contains("spring-boot-devtools") {
            s.devtools = true;
        }
        if a.contains("spring-boot-starter-aop") || a == "aspectjweaver" {
            s.aop = true;
        }
        if a.contains("spring-boot-starter-cache") {
            s.cache = true;
        }
    }
}

fn apply_build_text_heuristics(s: &mut ActiveStarters, text: &str) {
    if text.contains("spring-boot-starter-webflux") {
        s.webflux = true;
    }
    if text.contains("spring-boot-starter-web\"")
        || text.contains("spring-boot-starter-web'")
        || text.contains("spring-boot-starter-web<")
    {
        s.web = true;
    }
    if text.contains("spring-boot-starter-data-jpa") {
        s.data_jpa = true;
    }
    if text.contains("spring-boot-starter-data-jdbc") {
        s.data_jdbc = true;
    }
    if text.contains("spring-boot-starter-data-mongodb") {
        s.data_mongo = true;
    }
    if text.contains("spring-boot-starter-data-r2dbc") {
        s.data_r2dbc = true;
    }
    if text.contains("spring-boot-starter-security") {
        s.security = true;
    }
    if text.contains("spring-boot-starter-actuator") {
        s.actuator = true;
    }
    if text.contains("spring-boot-starter-validation") {
        s.validation = true;
    }
    if text.contains("spring-boot-starter-data-redis") {
        s.redis = true;
    }
    if text.contains("spring-kafka") {
        s.kafka = true;
    }
    if text.contains("spring-boot-starter-amqp") {
        s.amqp = true;
    }
    if text.contains("openfeign") {
        s.feign = true;
    }
    if text.contains("spring-boot-devtools") {
        s.devtools = true;
    }
    if text.contains("spring-boot-starter-aop") {
        s.aop = true;
    }
    if text.contains("spring-boot-starter-cache") {
        s.cache = true;
    }
}

fn load_project_metadata_files(project: &Project) -> BTreeMap<String, Vec<PropMeta>> {
    let mut by_file = BTreeMap::new();
    for f in find_metadata_files(project, 32) {
        if let Ok(text) = project.read_file(&f)
            && text.len() <= MAX_METADATA_FILE_BYTES
        {
            let props = parse_metadata_json(&text);
            if !props.is_empty() {
                by_file.insert(f, props);
            }
        }
    }
    by_file
}

pub fn bean_matches_profile(bean: &BeanDef, active_profile: Option<&str>) -> bool {
    bean.profiles.is_empty()
        || bean
            .profiles
            .iter()
            .any(|expr| profile_expression_matches(expr, active_profile))
}

pub fn bean_matches_type(bean: &BeanDef, target_type: &str) -> bool {
    bean.class_name == target_type
        || bean.class_fqn == target_type
        || bean.interfaces.iter().any(|i| i == target_type)
        || bean.superclass.as_deref() == Some(target_type)
        || bean.name == target_type
}

fn resolve_candidates(
    mut candidates: Vec<&BeanDef>,
    inj: &InjectionSite,
) -> (WiringStatus, Vec<ResolvedBeanTarget>) {
    if let Some((q, _)) = &inj.qualifier {
        candidates.retain(|b| b.name == *q || b.qualifiers.iter().any(|(bq, _)| bq == q));
    } else if candidates.len() > 1 && !inj.is_collection_or_provider {
        // Single-value injection resolves @Primary before the field/parameter name.
        // Collection/provider injection intentionally retains every matching bean.
        let primaries: Vec<&BeanDef> = candidates
            .iter()
            .copied()
            .filter(|b| b.is_primary)
            .collect();
        if primaries.len() == 1 {
            candidates = primaries;
        } else if primaries.is_empty() {
            let by_name: Vec<&BeanDef> = candidates
                .iter()
                .copied()
                .filter(|b| b.name == inj.field_or_param_name)
                .collect();
            if by_name.len() == 1 {
                candidates = by_name;
            }
        }
    }

    if candidates.is_empty() {
        let status = if !inj.required || inj.is_collection_or_provider {
            WiringStatus::OptionalMissing
        } else {
            WiringStatus::Missing
        };
        return (status, Vec::new());
    }

    let targets: Vec<ResolvedBeanTarget> = candidates
        .iter()
        .map(|b| ResolvedBeanTarget {
            bean_id: b.id.clone(),
            bean_name: b.name.clone(),
            class_name: b.class_name.clone(),
            is_primary: b.is_primary,
            file: b.file.clone(),
            range: b.name_range,
        })
        .collect();

    let status = if inj.is_collection_or_provider || targets.len() == 1 {
        WiringStatus::Resolved
    } else {
        WiringStatus::Ambiguous
    };
    (status, targets)
}

pub struct BeanLookupIndex<'a> {
    by_type: HashMap<&'a str, Vec<&'a BeanDef>>,
    by_id: HashMap<&'a str, &'a BeanDef>,
    has_beans: bool,
}

impl<'a> BeanLookupIndex<'a> {
    pub fn build(model: &'a SpringProjectModel, active_profile: Option<&str>) -> Self {
        let mut by_type: HashMap<&'a str, Vec<&'a BeanDef>> = HashMap::new();
        let mut by_id: HashMap<&'a str, &'a BeanDef> = HashMap::new();
        let mut has_beans = false;

        fn push_unique<'b>(bucket: &mut Vec<&'b BeanDef>, bean: &'b BeanDef) {
            if !bucket.iter().any(|existing| std::ptr::eq(*existing, bean)) {
                bucket.push(bean);
            }
        }

        for b in model.files.values().flat_map(|f| f.beans.iter()) {
            has_beans = true;
            if !bean_matches_profile(b, active_profile) {
                continue;
            }
            by_id.insert(b.id.as_str(), b);
            if !b.class_name.is_empty() {
                push_unique(by_type.entry(b.class_name.as_str()).or_default(), b);
            }
            if !b.class_fqn.is_empty() {
                push_unique(by_type.entry(b.class_fqn.as_str()).or_default(), b);
            }
            for iface in &b.interfaces {
                if !iface.is_empty() {
                    push_unique(by_type.entry(iface.as_str()).or_default(), b);
                }
            }
            if let Some(sup) = b.superclass.as_deref()
                && !sup.is_empty()
            {
                push_unique(by_type.entry(sup).or_default(), b);
            }
            if !b.name.is_empty() {
                push_unique(by_type.entry(b.name.as_str()).or_default(), b);
            }
        }

        Self {
            by_type,
            by_id,
            has_beans,
        }
    }

    pub fn has_beans(&self) -> bool {
        self.has_beans
    }

    pub fn bean_by_id(&self, id: &str) -> Option<&'a BeanDef> {
        self.by_id.get(id).copied()
    }

    pub fn resolve(&self, inj: &InjectionSite) -> (WiringStatus, Vec<ResolvedBeanTarget>) {
        let candidates: Vec<&BeanDef> = self
            .by_type
            .get(inj.target_type.as_str())
            .cloned()
            .unwrap_or_default();
        resolve_candidates(candidates, inj)
    }
}

pub fn resolve_injection(
    model: &SpringProjectModel,
    inj: &InjectionSite,
    active_profile: Option<&str>,
) -> (WiringStatus, Vec<ResolvedBeanTarget>) {
    let candidates: Vec<&BeanDef> = model
        .files
        .values()
        .flat_map(|f| f.beans.iter())
        .filter(|b| {
            bean_matches_profile(b, active_profile) && bean_matches_type(b, &inj.target_type)
        })
        .collect();
    resolve_candidates(candidates, inj)
}

impl SpringProjectModel {
    pub fn ensure_bean_graph(&mut self, active_profile: Option<&str>) {
        if !self.graph_dirty && self.graph_profile.as_deref() == active_profile {
            return;
        }
        let (edges, cycles) = compute_bean_graph(self, active_profile);
        self.bean_edges = edges;
        self.cycles = cycles;
        self.graph_dirty = false;
        self.graph_profile = active_profile.map(str::to_owned);
    }
}

pub fn compute_bean_graph(
    model: &SpringProjectModel,
    active_profile: Option<&str>,
) -> (Vec<BeanGraphEdge>, Vec<Vec<String>>) {
    let bean_idx = BeanLookupIndex::build(model, active_profile);
    let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut edges = Vec::new();
    let mut owner_map: HashMap<&str, &str> = HashMap::new();

    for b in model.files.values().flat_map(|f| f.beans.iter()) {
        if bean_matches_profile(b, active_profile) {
            owner_map.entry(b.name.as_str()).or_insert(b.id.as_str());
            owner_map
                .entry(b.class_name.as_str())
                .or_insert(b.id.as_str());
        }
    }

    for inj in model.files.values().flat_map(|f| f.injections.iter()) {
        let from_id = owner_map
            .get(inj.owner_bean.as_str())
            .or_else(|| owner_map.get(inj.owner_class.as_str()))
            .copied();
        let Some(from_id) = from_id else {
            continue;
        };
        let (_, targets) = bean_idx.resolve(inj);
        for t in targets {
            if t.bean_id == from_id {
                continue;
            }
            if let Some(target_bean) = bean_idx.bean_by_id(&t.bean_id) {
                adj.entry(from_id).or_default().push(target_bean.id.as_str());
            }
            edges.push(BeanGraphEdge {
                from_id: from_id.to_owned(),
                to_id: t.bean_id,
                label: inj.field_or_param_name.clone(),
                is_cycle: false,
            });
        }
    }

    // Iterative DFS cycle detection (zero-clone & stack-safe for arbitrary graph depths)
    let mut state: HashMap<&str, u8> = HashMap::with_capacity(adj.len()); // 0=unvisited, 1=visiting, 2=done
    let mut stack: Vec<&str> = Vec::new();
    let mut iter_stack: Vec<(&str, usize)> = Vec::new();
    let mut cycles: Vec<Vec<String>> = Vec::new();
    let mut cycle_edge_pairs: HashSet<(&str, &str)> = HashSet::new();

    let mut nodes: Vec<&str> = adj.keys().copied().collect();
    nodes.sort_unstable();
    for node in nodes {
        if state.contains_key(node) {
            continue;
        }
        state.insert(node, 1);
        stack.push(node);
        iter_stack.push((node, 0));
        while let Some((u, idx)) = iter_stack.last_mut() {
            let neighbors = adj.get(*u).map_or(&[][..], Vec::as_slice);
            if *idx < neighbors.len() {
                let v = neighbors[*idx];
                *idx += 1;
                match state.get(v).copied().unwrap_or(0) {
                    0 => {
                        state.insert(v, 1);
                        stack.push(v);
                        iter_stack.push((v, 0));
                    }
                    1 => {
                        if let Some(pos) = stack.iter().position(|&x| x == v) {
                            let slice = &stack[pos..];
                            for w in slice.windows(2) {
                                cycle_edge_pairs.insert((w[0], w[1]));
                            }
                            if let Some(&last) = slice.last() {
                                cycle_edge_pairs.insert((last, slice[0]));
                            }
                            if cycles.len() < 32 {
                                cycles.push(slice.iter().map(|s| (*s).to_owned()).collect());
                            }
                        }
                    }
                    _ => {}
                }
            } else if let Some((finished, _)) = iter_stack.pop() {
                stack.pop();
                state.insert(finished, 2);
            }
        }
    }

    if !cycle_edge_pairs.is_empty() {
        for e in &mut edges {
            if cycle_edge_pairs.contains(&(e.from_id.as_str(), e.to_id.as_str())) {
                e.is_cycle = true;
            }
        }
    }

    (edges, cycles)
}

/// Builds `DocumentIndexer` edges for cross-file navigation, Find Usages & Rename, and Gutter Markers.
/// Deliberately omits Java `@Value` <-> config edges already handled by OpenIDEA's built-in JDT configuration bridge,
/// and gates Java Spring Event / Java property-key markers by `HostFeatureGates` to avoid duplicating
/// native IDE features introduced in OpenIDEA v0.1.60 (API 1.23).
fn clamp_document_edges(edges: &mut Edges) {
    edges
        .definitions
        .retain(|a| !a.key.is_empty() && a.key.len() <= 1024);
    edges
        .references
        .retain(|a| !a.key.is_empty() && a.key.len() <= 1024);
    edges
        .markers
        .retain(|a| !a.key.is_empty() && a.key.len() <= 1024);
    edges.definitions.truncate(4096);
    let max_refs = 4096usize.saturating_sub(edges.definitions.len());
    edges.references.truncate(max_refs);
    edges.markers.truncate(4096);
    edges.aliases.truncate(256);
}

pub fn build_document_index_edges(
    doc: &IndexDoc,
    root: &str,
    cache: &mut ProjectCache,
    gates: crate::model::HostFeatureGates,
) -> Edges {
    if !is_spring_metadata_filename(&doc.path) && !should_index_path(&doc.path) {
        return Edges::default();
    }
    let base_name = doc.path.rsplit(['/', '\\']).next().unwrap_or(&doc.path);
    if matches!(
        base_name,
        "spring-configuration-metadata.json" | "additional-spring-configuration-metadata.json"
    ) {
        let parsed = crate::boot_metadata::parse_metadata_json(&doc.text);
        cache.upsert_custom_metadata_file(root, &doc.path, parsed.clone());
        let mut edges = Edges::default();
        if !parsed.is_empty() {
            let lines: Vec<&str> = doc.text.lines().collect();
            let props_start = lines
                .iter()
                .position(|l| l.contains("\"properties\""))
                .unwrap_or(0);
            let mut cursor_line = props_start;
            for prop in &parsed {
                let needle = format!("\"{}\"", prop.name);
                let mut matched = None;
                for idx in (cursor_line..lines.len()).chain(props_start..cursor_line) {
                    let line_str = lines[idx];
                    if let Some(name_pos) = line_str.find("\"name\"") {
                        let rest = &line_str[name_pos + "\"name\"".len()..];
                        if rest.trim_start().starts_with(':')
                            && let Some(rel_col) = rest.find(&needle)
                        {
                            let byte_col = name_pos + "\"name\"".len() + rel_col;
                            matched = Some((idx, line_str, byte_col));
                            cursor_line = idx;
                            break;
                        }
                    }
                }
                if let Some((line_idx, line_str, byte_col)) = matched {
                    let start_utf16 = line_str[..byte_col + 1].encode_utf16().count() as u32;
                    let end_utf16 = start_utf16 + prop.name.encode_utf16().count() as u32;
                    edges.definitions.push(Anchor {
                        key: format!("prop#{}", normalize_relaxed_key(&prop.name)),
                        range: Range::new(
                            Position::new(line_idx as u32, start_utf16),
                            Position::new(line_idx as u32, end_utf16),
                        ),
                    });
                }
            }
        }
        clamp_document_edges(&mut edges);
        return edges;
    }
    if matches!(
        base_name,
        "spring.factories" | "org.springframework.boot.autoconfigure.AutoConfiguration.imports"
    ) {
        let mut edges = Edges::default();
        let is_factories = base_name == "spring.factories";
        let mut in_value_continuation = false;
        for (line_idx, raw_line) in doc.text.lines().enumerate() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('!') {
                in_value_continuation = false;
                continue;
            }
            let effective_line = if is_factories {
                raw_line
            } else {
                raw_line.split('#').next().unwrap_or("")
            };
            let (rhs, rhs_offset) = if is_factories {
                if let Some(delim_idx) = effective_line.find(['=', ':']) {
                    in_value_continuation = effective_line.trim_end().ends_with('\\');
                    let off = delim_idx + 1;
                    (&effective_line[off..], off)
                } else if in_value_continuation {
                    in_value_continuation = effective_line.trim_end().ends_with('\\');
                    (effective_line, 0usize)
                } else {
                    continue;
                }
            } else {
                (effective_line, 0usize)
            };
            let rhs_clean = rhs.trim_end().trim_end_matches('\\');
            let mut cursor = rhs_offset;
            for part in rhs_clean.split(',') {
                let fqn = part.trim();
                let next_comma = effective_line[cursor..]
                    .find(',')
                    .map_or(effective_line.len(), |i| cursor + i + 1);
                if fqn.is_empty() || !fqn.contains('.') {
                    cursor = next_comma;
                    continue;
                }
                let simple = fqn.rsplit('.').next().unwrap_or(fqn);
                if simple.is_empty()
                    || !simple
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_uppercase())
                {
                    cursor = next_comma;
                    continue;
                }
                if let Some(rel_col) = effective_line[cursor..].find(fqn) {
                    let byte_col = cursor + rel_col;
                    let start_utf16 = effective_line[..byte_col].encode_utf16().count() as u32;
                    let end_utf16 = start_utf16 + fqn.encode_utf16().count() as u32;
                    edges.references.push(Anchor {
                        key: format!("bean-def#{simple}"),
                        range: Range::new(
                            Position::new(line_idx as u32, start_utf16),
                            Position::new(line_idx as u32, end_utf16),
                        ),
                    });
                    cursor = (byte_col + fqn.len()).max(next_comma);
                } else {
                    cursor = next_comma;
                }
            }
        }
        clamp_document_edges(&mut edges);
        return edges;
    }
    let lang = detect_language_from_path(&doc.path);
    let hash = content_hash(&doc.text);
    let cached_hit = cache
        .projects
        .get(root)
        .is_some_and(|m| m.file_hashes.get(&doc.path) == Some(&hash));
    if !cached_hit {
        let parsed = parse_file(&doc.path, lang, &doc.text);
        cache.insert_file_facts(root, &doc.path, hash, parsed);
    }
    let Some(facts) = cache
        .projects
        .get(root)
        .and_then(|m| m.files.get(&doc.path))
    else {
        return Edges::default();
    };

    let mut edges = Edges::default();

    let emit_java_bean_markers = if matches!(lang, "java")
        && (!facts.beans.is_empty() || !facts.injections.is_empty())
    {
        gates.emit_java_bean_markers
    } else {
        !matches!(lang, "java")
    };

    // 1. Beans & interfaces -> bean-def#<Type>, bean-def#<name>, and optional bean-inject# markers
    for b in &facts.beans {
        edges.definitions.push(Anchor {
            key: format!("bean-def#{}", b.class_name),
            range: b.name_range,
        });
        if b.name != b.class_name {
            edges.definitions.push(Anchor {
                key: format!("bean-def#{}", b.name),
                range: b.name_range,
            });
        }
        for iface in &b.interfaces {
            edges.aliases.push(Alias {
                prefix: format!("bean-def#{iface}#"),
                target: format!("bean-def#{}#", b.class_name),
            });
            edges.definitions.push(Anchor {
                key: format!("bean-def#{iface}"),
                range: b.name_range,
            });
        }
        for (q, q_range) in &b.qualifiers {
            edges.definitions.push(Anchor {
                key: format!("qualifier#{q}"),
                range: *q_range,
            });
            edges.definitions.push(Anchor {
                key: format!("bean-def#qual:{q}"),
                range: b.name_range,
            });
        }
        // Gutter icon on Bean definition (Java bean markers gated by showJavaBeanGutterMarkers to avoid duplicating IDE's Java Spring icons)
        if emit_java_bean_markers {
            edges.markers.push(Anchor {
                key: format!("bean-inject#{}", b.class_name),
                range: b.name_range,
            });
        }
    }

    // 2. Injection sites -> bean-inject#<target> definitions, bean-def#<target> refs & markers, qualifier# refs
    for inj in &facts.injections {
        edges.definitions.push(Anchor {
            key: format!("bean-inject#{}", inj.target_type),
            range: inj.range,
        });
        let target_key = if let Some((q, qr)) = &inj.qualifier {
            edges.references.push(Anchor {
                key: format!("qualifier#{q}"),
                range: *qr,
            });
            format!("bean-def#qual:{q}")
        } else {
            format!("bean-def#{}", inj.target_type)
        };
        edges.references.push(Anchor {
            key: target_key.clone(),
            range: inj.type_range,
        });
        if inj.qualifier.is_some() || emit_java_bean_markers {
            edges.markers.push(Anchor {
                key: target_key,
                range: inj.range,
            });
        }
    }

    // 3. Spring Events -> bidirectional publisher <-> listener
    // On OpenIDEA >= 1.23 (v0.1.60+), Java Spring Event gutter icons are built in (#9758),
    // so only emit Java event gutter markers when `gates.emit_java_event_markers` is true.
    let emit_event_markers = facts.is_kotlin || !matches!(lang, "java") || gates.emit_java_event_markers;
    for ev in &facts.event_sites {
        match ev.kind {
            EventKind::Publisher => {
                edges.definitions.push(Anchor {
                    key: format!("event-pub#{}", ev.event_type),
                    range: ev.range,
                });
                if emit_event_markers {
                    edges.markers.push(Anchor {
                        key: format!("event-listener#{}", ev.event_type),
                        range: ev.range,
                    });
                }
            }
            EventKind::Listener => {
                edges.definitions.push(Anchor {
                    key: format!("event-listener#{}", ev.event_type),
                    range: ev.range,
                });
                if emit_event_markers {
                    edges.markers.push(Anchor {
                        key: format!("event-pub#{}", ev.event_type),
                        range: ev.range,
                    });
                }
            }
        }
    }

    // 4. Config properties (Kotlin + @ConditionalOnProperty gated by host API version)
    if let Some(cf) = &facts.config_file {
        for e in &cf.entries {
            edges.definitions.push(Anchor {
                key: format!("prop#{}", e.relaxed_key),
                range: e.key_range,
            });
        }
    }
    for v in &facts.value_sites {
        if let Some(k) = &v.prop_key
            && (facts.is_kotlin || (v.is_conditional_on_property && gates.emit_java_property_nav))
        {
            let rk = normalize_relaxed_key(k);
            edges.references.push(Anchor {
                key: format!("prop#{rk}"),
                range: v.key_range,
            });
            edges.markers.push(Anchor {
                key: format!("prop#{rk}"),
                range: v.key_range,
            });
        }
    }

    clamp_document_edges(&mut edges);
    edges
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_beans_primary_qualifier_and_detects_cycles() {
        let mut cache = ProjectCache::default();
        cache.update_file(
            "/p",
            "/p/Repo.java",
            "java",
            "public interface Repo {}\n@Repository @Primary public class JpaRepo implements Repo {}\n@Repository @Qualifier(\"cache\") public class CacheRepo implements Repo {}",
            None,
        );
        cache.update_file(
            "/p",
            "/p/ServiceA.java",
            "java",
            "@Service public class ServiceA { @Autowired Repo repo; @Autowired ServiceB b; }",
            None,
        );
        cache.update_file(
            "/p",
            "/p/ServiceB.java",
            "java",
            "@Service public class ServiceB { @Autowired ServiceA a; }",
            None,
        );
        let model = cache.projects.get("/p").unwrap();
        assert!(!model.cycles.is_empty(), "A <-> B cycle should be detected");

        let a_injs: Vec<_> = model
            .files
            .get("/p/ServiceA.java")
            .unwrap()
            .injections
            .iter()
            .collect();
        let (st, targets) = resolve_injection(model, a_injs[0], None);
        assert_eq!(st, WiringStatus::Resolved);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].class_name, "JpaRepo"); // @Primary wins!
    }

    #[test]
    fn primary_precedes_name_fallback_and_optional_is_single_valued() {
        let mut cache = ProjectCache::default();
        cache.update_file_lazy(
            "/p",
            "/p/Repos.java",
            "java",
            "@Repository(\"repo\") class NamedRepo implements Repo {}\n@Repository(\"other\") @Primary class PrimaryRepo implements Repo {}",
        );
        cache.update_file_lazy(
            "/p",
            "/p/Service.java",
            "java",
            "@Service class Service { @Autowired Repo repo; @Autowired Optional<Repo> optional; @Autowired List<Repo> all; }",
        );
        let model = cache.projects.get("/p").unwrap();
        let injections = &model.files.get("/p/Service.java").unwrap().injections;
        let lookup = BeanLookupIndex::build(model, None);

        let (status, targets) = lookup.resolve(&injections[0]);
        assert_eq!(status, WiringStatus::Resolved);
        assert_eq!(targets[0].class_name, "PrimaryRepo");
        let (optional_status, optional_targets) = resolve_injection(model, &injections[1], None);
        assert_eq!(optional_status, WiringStatus::Resolved);
        assert_eq!(optional_targets.len(), 1);
        assert_eq!(optional_targets[0].class_name, "PrimaryRepo");
        let (list_status, list_targets) = lookup.resolve(&injections[2]);
        assert_eq!(list_status, WiringStatus::Resolved);
        assert_eq!(list_targets.len(), 2);

        let mut ambiguous_cache = ProjectCache::default();
        ambiguous_cache.update_file_lazy(
            "/p",
            "/p/Repos.java",
            "java",
            "@Repository(\"one\") class OneRepo implements Repo {}\n@Repository(\"two\") class TwoRepo implements Repo {}",
        );
        ambiguous_cache.update_file_lazy(
            "/p",
            "/p/Service.java",
            "java",
            "@Service class Service { @Autowired Optional<Repo> optional; }",
        );
        let ambiguous_model = ambiguous_cache.projects.get("/p").unwrap();
        let optional = &ambiguous_model
            .files
            .get("/p/Service.java")
            .unwrap()
            .injections[0];
        let (status, targets) = resolve_injection(ambiguous_model, optional, None);
        assert_eq!(status, WiringStatus::Ambiguous);
        assert_eq!(targets.len(), 2);
    }

    #[test]
    fn cached_roots_do_not_match_sibling_prefixes() {
        let mut cache = ProjectCache::default();
        cache.get_or_init("/p");
        cache.get_or_init("/p/nested");
        assert_eq!(cache.resolve_root_for_doc("/p/nested/A.java"), "/p/nested");
        assert_eq!(cache.resolve_root_for_doc("/p2/A.java"), "/p2");
        assert_eq!(cache.resolve_root_for_doc("C:\\p2\\A.java"), "C:\\p2");
    }

    #[test]
    fn bean_graph_scales_linearly_with_hundreds_of_beans_and_injections() {
        let mut cache = ProjectCache::default();
        let mut model = SpringProjectModel {
            root: "/big".into(),
            ..SpringProjectModel::default()
        };
        for i in 0..300usize {
            let path = format!("/big/Svc{i}.java");
            let next1 = (i + 1) % 300;
            let next2 = (i + 2) % 300;
            let next3 = (i + 3) % 300;
            let src = format!(
                "@Service\npublic class Svc{i} {{\n    @Autowired Svc{next1} a;\n    @Autowired Svc{next2} b;\n    @Autowired Svc{next3} c;\n}}\n"
            );
            let facts = parse_file(&path, "java", &src);
            model.file_hashes.insert(path.clone(), content_hash(&src));
            model.files.insert(path, facts);
        }
        cache.projects.insert("/big".into(), model);
        let m = cache.projects.get_mut("/big").unwrap();
        let (edges, cycles) = compute_bean_graph(m, None);
        assert_eq!(edges.len(), 900);
        assert!(!cycles.is_empty());
    }

    #[test]
    fn large_file_guard_and_non_spring_prefilter() {
        let huge = format!(
            "@Service\npublic class Huge {{\n{}\n}}\n",
            "int x = 1;\n".repeat(120_000)
        );
        assert!(huge.len() > MAX_PARSE_BYTES);
        let huge_facts = parse_file("/p/Huge.java", "java", &huge);
        assert!(huge_facts.beans.is_empty());

        let pojo = "package com.example;\npublic class UserDto {\n    private String name;\n    public String getName() { return name; }\n}\n";
        let pojo_facts = parse_file("/p/UserDto.java", "java", pojo);
        assert!(pojo_facts.beans.is_empty());
        assert!(pojo_facts.injections.is_empty());
        assert!(pojo_facts.endpoints.is_empty());

        let spring_svc = "@Service\npublic class MySvc {}\n";
        assert_eq!(
            parse_file("/p/MySvc.java", "java", spring_svc).beans.len(),
            1
        );

        let spring_repo = "public interface MyRepo extends JpaRepository<User, Long> {}\n";
        assert_eq!(
            parse_file("/p/MyRepo.java", "java", spring_repo)
                .repositories
                .len(),
            1
        );

        let webflux = "class R { RouterFunction<?> f() { return route().GET(\"/hi\", r -> null).build(); } }\n";
        assert_eq!(parse_file("/p/R.java", "java", webflux).endpoints.len(), 1);
    }

    #[test]
    fn model_for_doc_ignores_non_spring_paths_without_panicking() {
        let mut cache = ProjectCache::default();
        assert!(
            cache
                .model_for_doc("/p/docker-compose.yml", "yaml", "services:\n  db:\n    image: postgres\n", None)
                .is_none()
        );
        assert!(
            cache
                .model_for_doc("/p/gradle.properties", "properties", "org.gradle.daemon=true\n", None)
                .is_none()
        );
        assert!(
            cache
                .model_for_doc_with_graph("Untitled-1", "yaml", "foo: bar\n", None)
                .is_none()
        );
        assert!(cache.projects.is_empty());
    }

    #[test]
    fn empty_pojo_pruning_and_structural_graph_dirty_check() {
        let mut cache = ProjectCache::default();
        let pojo_path = "/p/src/main/java/com/example/UserDto.java";
        let pojo_src = "package com.example;\npublic class UserDto { private String name; }\n";
        cache.update_file_lazy("/p", pojo_path, "java", pojo_src);

        {
            let m = cache.projects.get("/p").expect("project created");
            assert!(
                m.file_hashes.contains_key(pojo_path),
                "hash should be retained for empty POJO"
            );
            assert!(
                !m.files.contains_key(pojo_path),
                "empty POJO FileFacts should be pruned from files map"
            );
            assert!(!m.graph_dirty);
        }

        // Second call with identical text should hit file_hashes cache cleanly
        cache.update_file_lazy("/p", pojo_path, "java", pojo_src);
        assert!(!cache.projects.get("/p").unwrap().files.contains_key(pojo_path));

        // Bean file: comment/line edit must NOT mark bean graph dirty, whereas adding @Autowired DOES
        let svc_path = "/p/src/main/java/com/example/OrderSvc.java";
        cache.update_file(
            "/p",
            svc_path,
            "java",
            "@Service\npublic class OrderSvc {\n  public void ping() {}\n}\n",
            None,
        );
        assert!(!cache.projects.get("/p").unwrap().graph_dirty);

        cache.update_file_lazy(
            "/p",
            svc_path,
            "java",
            "@Service\npublic class OrderSvc {\n  public void ping() { /* edited body */ int x = 1; }\n}\n",
        );
        assert!(
            !cache.projects.get("/p").unwrap().graph_dirty,
            "method-body/comment change should keep bean graph clean"
        );

        cache.update_file_lazy(
            "/p",
            svc_path,
            "java",
            "@Service\npublic class OrderSvc {\n  @Autowired Repo repo;\n}\n",
        );
        assert!(
            cache.projects.get("/p").unwrap().graph_dirty,
            "adding an @Autowired field must mark bean graph dirty"
        );
    }

    /// Run explicitly with `cargo test scale_100k_files_benchmark -- --ignored --nocapture`.
    #[test]
    #[ignore = "performance benchmark"]
    fn scale_100k_files_benchmark() {
        let mut cache = ProjectCache::default();
        let started = Instant::now();

        let pojo_src = "package com.example.dto;\nimport lombok.Data;\n@Data\npublic class UserDto {\n    private String cacheKey;\n    @Override public String toString() { return getValue(); }\n    public String getValue() { return \"ok\"; }\n}\n";
        let pom_src = "<project><properties><java.version>${project.version}</java.version></properties></project>";
        let yml_non_spring = "services:\n  api:\n    image: app:latest\n";

        // 1. 80,000 Java POJOs
        for i in 0..80_000usize {
            let path = format!("/mono/mod{}/src/main/java/com/example/dto/Dto{i}.java", i % 50);
            if should_index_path(&path) {
                cache.update_file_lazy("/mono", &path, "java", pojo_src);
            }
        }

        // 2. 15,000 non-Spring XML / build / JS / JSON files
        for i in 0..15_000usize {
            let path = match i % 4 {
                0 => format!("/mono/mod{}/pom.xml", i % 50),
                1 => format!("/mono/mod{}/src/main/resources/mapper/M{i}.xml", i % 50),
                2 => format!("/mono/frontend/src/file{i}.ts"),
                _ => format!("/mono/mod{}/target/generated/Gen{i}.java", i % 50),
            };
            if should_index_path(&path) {
                let lang = detect_language_from_path(&path);
                let text = if lang == "xml" { pom_src } else { pojo_src };
                cache.update_file_lazy("/mono", &path, lang, text);
            }
        }

        // 3. 3,000 non-Spring YAML/properties files
        for i in 0..3_000usize {
            let path = format!("/mono/k8s/deploy-{i}.yml");
            if should_index_path(&path) {
                cache.update_file_lazy("/mono", &path, "yaml", yml_non_spring);
            }
        }

        // 4. 2,000 real Spring files (Beans, Controllers, Repositories, Configs)
        for i in 0..2_000usize {
            let (path, lang, src) = if i < 10 {
                (
                    format!("/mono/svc{i}/src/main/resources/application.yml"),
                    "yaml",
                    "server:\n  port: 8080\nspring:\n  application:\n    name: demo\n".to_owned(),
                )
            } else {
                let next = 10 + ((i + 1) % 1990);
                (
                    format!("/mono/mod{}/src/main/java/com/example/Svc{i}.java", i % 50),
                    "java",
                    format!(
                        "@Service\npublic class Svc{i} {{\n    @Autowired Svc{next} next;\n}}\n"
                    ),
                )
            };
            if should_index_path(&path) {
                cache.update_file_lazy("/mono", &path, lang, &src);
            }
        }

        let model = cache.projects.get_mut("/mono").expect("mono model");
        model.ensure_bean_graph(None);
        let elapsed = started.elapsed();
        eprintln!(
            "100k-file pipeline: elapsed={elapsed:?}, files={}, file_hashes={}, edges={}",
            model.files.len(),
            model.file_hashes.len(),
            model.bean_edges.len()
        );
        assert!(model.files.len() <= 2_050);
        assert!(model.file_hashes.len() <= MAX_EMPTY_FILE_HASHES + 2_050);
    }
}
