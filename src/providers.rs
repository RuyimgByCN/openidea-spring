use crate::boot_metadata::MetadataIndex;
use crate::data_jpa::derived_method_completions;
use crate::index::{BeanLookupIndex, ProjectCache};
use crate::model::{EndpointKind, EventKind, HostFeatureGates, SpringProjectModel, WiringStatus};
use crate::parser_config::{config_entry_at, properties_to_yaml, yaml_to_properties};
use crate::parser_java::convert_field_injection_to_constructor_at;
use crate::text_util::{LineIndex, normalize_relaxed_key, position_contains, word_at};
use openidea_plugin::providers::{
    CodeAction, CompletionItem, CompletionKind, CompletionList, Document, InlineSuggestion,
    LineMarker, ResolvableCompletionItem, ResolvableCompletionList,
};
use openidea_plugin::{ContentTab, Error, Location, PickItem, Position, Range, TextEdit, host};
use std::collections::BTreeSet;

pub fn completion(
    cache: &mut ProjectCache,
    doc: &Document,
    at: Position,
    _trigger: Option<&str>,
    active_profile: Option<&str>,
) -> Vec<CompletionItem> {
    let Some(model) = cache.model_for_doc(&doc.path, &doc.language, &doc.text, active_profile) else {
        return Vec::new();
    };
    let line_idx = LineIndex::new(&doc.text);

    // 1. YAML / Properties completion
    if matches!(doc.language.as_str(), "yaml" | "yml" | "properties") {
        let meta_idx = model.metadata_index();
        let ls = line_idx.line_start_byte(at.line);
        let cursor_byte = line_idx.pos_to_byte(&doc.text, at);
        let before_cursor = &doc.text[ls..cursor_byte.min(doc.text.len())];

        // Value completion after `:` or `=`
        if let Some((left, right)) = before_cursor
            .split_once(':')
            .or_else(|| before_cursor.split_once('='))
        {
            let right_trimmed = right.trim();
            if let Some(ph_start) = right_trimmed.rfind("${")
                && !right_trimmed[ph_start..].contains('}')
            {
                let prefix = &right_trimmed[ph_start + 2..];
                return complete_config_keys(model, &meta_idx, prefix, active_profile);
            }
            let full_key = resolve_yaml_line_key(&doc.text, &line_idx, at.line, left.trim());
            if let Some(meta) = meta_idx.get(&full_key) {
                let mut items = Vec::new();
                for val in &meta.allowed_values {
                    if right_trimmed.is_empty()
                        || val
                            .to_ascii_lowercase()
                            .starts_with(&right_trimmed.to_ascii_lowercase())
                    {
                        items.push(CompletionItem {
                            detail: Some(meta.name.clone()),
                            documentation: Some(meta.description.clone()),
                            ..CompletionItem::new(val, CompletionKind::EnumMember)
                        });
                    }
                }
                if (meta.type_name.ends_with("Boolean") || meta.type_name == "boolean")
                    && items.is_empty()
                {
                    for b in ["true", "false"] {
                        items.push(CompletionItem::new(b, CompletionKind::Value));
                    }
                }
                return items;
            }
            return Vec::new();
        }

        // Key completion
        let prefix = before_cursor.trim();
        let full_prefix = if doc.language == "properties" {
            prefix.to_owned()
        } else {
            resolve_yaml_prefix_for_completion(&doc.text, &line_idx, at.line, before_cursor)
        };
        let replace = word_at(&doc.text, &line_idx, at).map(|(_, r)| r);
        return meta_idx
            .complete(&full_prefix, 60)
            .into_iter()
            .map(|m| {
                let insert = if doc.language == "properties" {
                    format!("{}=", m.name)
                } else {
                    let seg = m.name.rsplit('.').next().unwrap_or(&m.name);
                    format!("{seg}: ")
                };
                CompletionItem {
                    label: m.name.clone(),
                    detail: Some(short_java_type(&m.type_name)),
                    kind: Some(CompletionKind::Property),
                    insert_text: insert,
                    snippet: false,
                    replace,
                    sort_text: Some(if m.deprecated {
                        format!("z_{}", m.name)
                    } else {
                        format!("a_{}", m.name)
                    }),
                    filter_text: Some(m.name.clone()),
                    documentation: Some(format!(
                        "{}{}",
                        m.description,
                        m.default_value
                            .as_deref()
                            .map(|d| format!("\n\nDefault: `{d}`"))
                            .unwrap_or_default()
                    )),
                    additional_edits: Vec::new(),
                }
            })
            .collect();
    }

    // 2. Java / Kotlin completions
    let ls = line_idx.line_start_byte(at.line);
    let cursor_byte = line_idx.pos_to_byte(&doc.text, at);
    let before = &doc.text[ls..cursor_byte.min(doc.text.len())];

    // Inside `@Value("${...")`
    if before.contains("@Value") && before.contains("${")
        && let Some(pos) = before.rfind("${") {
            let prefix = &before[pos + 2..];
            let meta_idx = model.metadata_index();
            return complete_config_keys(model, &meta_idx, prefix, active_profile);
        }

    // Inside `@Qualifier("...")`
    if before.contains("@Qualifier(") {
        let prefix = before.rsplit('"').next().unwrap_or("");
        let mut names = BTreeSet::new();
        for b in model.all_beans() {
            names.insert((b.name.clone(), b.class_name.clone()));
            for (q, _) in &b.qualifiers {
                names.insert((q.clone(), b.class_name.clone()));
            }
        }
        return names
            .into_iter()
            .filter(|(n, _)| {
                prefix.is_empty()
                    || n.to_ascii_lowercase()
                        .contains(&prefix.to_ascii_lowercase())
            })
            .take(50)
            .map(|(n, cls)| CompletionItem {
                detail: Some(format!("Bean ({cls})")),
                ..CompletionItem::new(&n, CompletionKind::Reference)
            })
            .collect();
    }

    // Inside `@Profile("...")`
    if before.contains("@Profile(") {
        return model
            .all_profiles()
            .into_iter()
            .map(|p| CompletionItem {
                detail: Some("Spring Profile".into()),
                ..CompletionItem::new(&p, CompletionKind::Constant)
            })
            .collect();
    }

    // Inside `@PathVariable("...")` -> suggest `{var}` from route
    if before.contains("@PathVariable(")
        && let Some(facts) = model.files.get(&doc.path) {
            let mut vars = BTreeSet::new();
            for ep in &facts.endpoints {
                for seg in ep.full_path.split('/') {
                    if let Some(v) = seg.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                        let clean = v.split(':').next().unwrap_or(v);
                        vars.insert(clean.to_owned());
                    }
                }
            }
            return vars
                .into_iter()
                .map(|v| CompletionItem {
                    detail: Some("Route path variable".into()),
                    ..CompletionItem::new(&v, CompletionKind::Variable)
                })
                .collect();
        }

    // Inside Repository interface -> derived query methods & `@Query` `:param`
    if let Some(facts) = model.files.get(&doc.path) {
        for repo in &facts.repositories {
            if at.line >= repo.line {
                if before.contains(':') {
                    let mut out = Vec::new();
                    for m in &repo.methods {
                        if (at.line as i32 - m.line as i32).abs() <= 5 {
                            for pn in &m.param_names {
                                out.push(CompletionItem {
                                    detail: Some("Method parameter".into()),
                                    ..CompletionItem::new(pn, CompletionKind::Variable)
                                });
                            }
                            for (ep, _) in &m.explicit_params {
                                out.push(CompletionItem {
                                    detail: Some("@Param".into()),
                                    ..CompletionItem::new(ep, CompletionKind::Variable)
                                });
                            }
                        }
                    }
                    if !out.is_empty() {
                        return out;
                    }
                }
                let trimmed = before.trim();
                if (trimmed.is_empty()
                    || trimmed.starts_with("find")
                    || trimmed.starts_with("count")
                    || trimmed.starts_with("exists")
                    || trimmed.starts_with("delete"))
                    && let Some(entity) = model
                        .all_entities()
                        .into_iter()
                        .find(|e| e.name == repo.entity_type)
                    {
                        return derived_method_completions(entity)
                            .into_iter()
                            .filter(|(label, _)| {
                                trimmed.is_empty()
                                    || label
                                        .to_ascii_lowercase()
                                        .starts_with(&trimmed.to_ascii_lowercase())
                            })
                            .take(40)
                            .map(|(label, sig)| CompletionItem {
                                label,
                                detail: Some(format!("Derived query on {}", entity.name)),
                                kind: Some(CompletionKind::Method),
                                insert_text: format!("{sig};"),
                                snippet: false,
                                replace: None,
                                sort_text: None,
                                filter_text: None,
                                documentation: Some(format!("```java\n{sig};\n```")),
                                additional_edits: Vec::new(),
                            })
                            .collect();
                    }
            }
        }
    }

    Vec::new()
}

/// Multi-variant inline ghost text (API 1.26 `Providers::inline_completions`).
/// Provides ranked suggestions (up to 8) for Spring Data JPA derived query methods
/// and Spring Boot `application.yml` / `application.properties` keys & values.
pub fn inline_completions(
    cache: &mut ProjectCache,
    doc: &Document,
    at: Position,
    active_profile: Option<&str>,
) -> Vec<InlineSuggestion> {
    let Some(model) = cache.model_for_doc(&doc.path, &doc.language, &doc.text, active_profile) else {
        return Vec::new();
    };
    let line_idx = LineIndex::new(&doc.text);
    let ls = line_idx.line_start_byte(at.line);
    let le = line_idx.line_end_byte(&doc.text, at.line);
    let cursor_byte = line_idx.pos_to_byte(&doc.text, at).min(le);
    let before_cursor = &doc.text[ls..cursor_byte];
    let after_cursor = &doc.text[cursor_byte..le];

    if !after_cursor.trim().is_empty() {
        return Vec::new();
    }

    // 1. Spring Boot YAML / Properties ghost text
    if matches!(doc.language.as_str(), "yaml" | "yml" | "properties") {
        let meta_idx = model.metadata_index();
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();

        // Value ghost text after `:` or `=`
        if let Some((left, right)) = before_cursor
            .split_once(':')
            .or_else(|| before_cursor.split_once('='))
        {
            let right_trimmed = right.trim_start();
            let full_key = resolve_yaml_line_key(&doc.text, &line_idx, at.line, left.trim());
            if let Some(meta) = meta_idx.get(&full_key) {
                let mut values: Vec<&str> = meta.allowed_values.iter().map(String::as_str).collect();
                if values.is_empty()
                    && (meta.type_name.ends_with("Boolean") || meta.type_name == "boolean")
                {
                    values.extend(["true", "false"]);
                }
                if values.is_empty()
                    && let Some(def) = meta.default_value.as_deref()
                    && !def.is_empty()
                    && !def.contains('\n')
                {
                    values.push(def);
                }
                let need_space = doc.language != "properties" && right.is_empty();
                for val in values {
                    if val
                        .to_ascii_lowercase()
                        .starts_with(&right_trimmed.to_ascii_lowercase())
                        && val.len() > right_trimmed.len()
                    {
                        let suffix = format!(
                            "{}{}",
                            if need_space { " " } else { "" },
                            &val[right_trimmed.len()..]
                        );
                        if seen.insert(suffix.clone()) {
                            out.push(InlineSuggestion {
                                insert_text: suffix,
                                replace: None,
                            });
                            if out.len() >= 8 {
                                break;
                            }
                        }
                    }
                }
            }
            return out;
        }

        // Key ghost text (require >= 2 typed characters to avoid noisy suggestions)
        let prefix = before_cursor.trim();
        if prefix.len() < 2 {
            return Vec::new();
        }
        let full_prefix = if doc.language == "properties" {
            prefix.to_owned()
        } else {
            resolve_yaml_prefix_for_completion(&doc.text, &line_idx, at.line, before_cursor)
        };
        let mut matches = meta_idx.complete(&full_prefix, 24);
        matches.sort_by(|a, b| a.deprecated.cmp(&b.deprecated).then_with(|| a.name.cmp(&b.name)));

        for m in matches {
            let Some(remaining) = m.name.strip_prefix(&full_prefix) else {
                continue;
            };
            let default_hint = m
                .default_value
                .as_deref()
                .filter(|d| !d.is_empty() && d.len() <= 32 && !d.contains('\n'));
            let insert_text = if doc.language == "properties" {
                match default_hint {
                    Some(def) => format!("{remaining}={def}"),
                    None => format!("{remaining}="),
                }
            } else if let Some((seg, _)) = remaining.split_once('.') {
                format!("{seg}:")
            } else {
                match default_hint {
                    Some(def) => format!("{remaining}: {def}"),
                    None => format!("{remaining}: "),
                }
            };
            if !insert_text.is_empty() && seen.insert(insert_text.clone()) {
                out.push(InlineSuggestion {
                    insert_text,
                    replace: None,
                });
                if out.len() >= 8 {
                    break;
                }
            }
        }
        return out;
    }

    // 2. Java / Kotlin Spring Data JPA Repository derived query ghost text
    if matches!(doc.language.as_str(), "java" | "kotlin")
        && let Some(facts) = model.files.get(&doc.path)
    {
        let ident_start = before_cursor
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .map(|i| i + 1)
            .unwrap_or(0);
        let ident = &before_cursor[ident_start..];
        let is_derived_prefix = ["findBy", "findAllBy", "countBy", "existsBy", "deleteBy"]
            .iter()
            .any(|p| ident.starts_with(p));
        if !is_derived_prefix {
            return Vec::new();
        }
        let has_return_type = !before_cursor[..ident_start].trim().is_empty();
        let ident_start_col = before_cursor[..ident_start].encode_utf16().count() as u32;
        let ident_range = Range::new(Position::new(at.line, ident_start_col), at);

        for repo in &facts.repositories {
            if at.line >= repo.line
                && let Some(entity) = model
                    .all_entities()
                    .into_iter()
                    .find(|e| e.name == repo.entity_type)
            {
                let mut candidates: Vec<(String, String)> = derived_method_completions(entity)
                    .into_iter()
                    .filter(|(label, _)| label.starts_with(ident) && label.len() > ident.len())
                    .collect();
                // Rank shorter, direct derived queries first (e.g. `findByEmail` before `findByEmailContainingIgnoreCase`)
                candidates.sort_by(|a, b| a.0.len().cmp(&b.0.len()).then_with(|| a.0.cmp(&b.0)));

                let mut out = Vec::new();
                let mut seen = BTreeSet::new();
                for (label, sig) in candidates {
                    let suggestion = if has_return_type {
                        if let Some(pos) = sig.find(&label) {
                            let tail = format!("{};", &sig[pos + ident.len()..]);
                            InlineSuggestion {
                                insert_text: tail,
                                replace: None,
                            }
                        } else {
                            continue;
                        }
                    } else {
                        InlineSuggestion {
                            insert_text: format!("{sig};"),
                            replace: Some(ident_range),
                        }
                    };
                    if seen.insert(suggestion.insert_text.clone()) {
                        out.push(suggestion);
                        if out.len() >= 8 {
                            break;
                        }
                    }
                }
                return out;
            }
        }
    }

    Vec::new()
}

pub fn completion_list(
    cache: &mut ProjectCache,
    doc: &Document,
    at: Position,
    trigger: Option<&str>,
    active_profile: Option<&str>,
) -> CompletionList {
    let mut items = completion(cache, doc, at, trigger, active_profile);
    let incomplete = items.len() > 80
        || (matches!(doc.language.as_str(), "java" | "kotlin") && !items.is_empty());
    if items.len() > 80 {
        items.truncate(80);
    }
    CompletionList { items, incomplete }
}

/// Wraps Spring completions with lazy resolution tokens (`CompletionResolveProvider`, API 1.21)
/// so rich Spring Boot metadata and bean documentation can load on selection.
pub fn resolvable_completion_list(
    cache: &mut ProjectCache,
    doc: &Document,
    at: Position,
    trigger: Option<&str>,
    active_profile: Option<&str>,
) -> ResolvableCompletionList {
    let list = completion_list(cache, doc, at, trigger, active_profile);
    let is_config = matches!(doc.language.as_str(), "yaml" | "yml" | "properties");
    let items = list
        .items
        .into_iter()
        .map(|item| {
            let data = match item.kind {
                Some(CompletionKind::Property) => Some(format!("prop:{}", item.label)),
                Some(CompletionKind::Reference) if !is_config => {
                    Some(format!("qual:{}", item.label))
                }
                _ => None,
            };
            ResolvableCompletionItem { item, data }
        })
        .collect();
    ResolvableCompletionList {
        items,
        incomplete: list.incomplete,
    }
}

/// Lazily resolves documentation & details for a focused Spring completion item without
/// mutating `label`, `insert_text`, or `replace`.
pub fn resolve_completion_item(
    cache: &mut ProjectCache,
    doc: &Document,
    resolvable: ResolvableCompletionItem,
    active_profile: Option<&str>,
) -> CompletionItem {
    let mut out = resolvable.item;
    let Some(token) = resolvable.data else {
        return out;
    };
    let Some(model) = cache.model_for_doc(&doc.path, &doc.language, &doc.text, active_profile) else {
        return out;
    };

    if let Some(prop_key) = token.strip_prefix("prop:") {
        let meta_idx = model.metadata_index();
        let eff = model.effective_properties(active_profile);
        let rk = normalize_relaxed_key(prop_key);
        let mut sections = Vec::new();
        if let Some(meta) = meta_idx.get(prop_key) {
            if out.detail.is_none() {
                out.detail = Some(short_java_type(&meta.type_name));
            }
            sections.push(format!("**Spring Boot Property** `{}`", meta.name));
            sections.push(format!("Type: `{}`", meta.type_name));
            if let Some(def) = &meta.default_value {
                sections.push(format!("Default: `{def}`"));
            }
            if !meta.description.is_empty() {
                sections.push(meta.description.clone());
            }
            if meta.deprecated {
                let repl = meta
                    .replacement
                    .as_deref()
                    .map(|r| format!(" → `{r}`"))
                    .unwrap_or_default();
                sections.push(format!("> **Deprecated**{repl}"));
            }
        }
        if let Some(active_val) = eff.iter().find(|p| p.relaxed_key == rk) {
            sections.push(format!(
                "Active (`{}`): `{}` *(from `{}`)*",
                active_val.source_profile, active_val.masked_value, active_val.source_file
            ));
        }
        if !sections.is_empty() {
            out.documentation = Some(sections.join("\n\n"));
        }
    } else if let Some(qual) = token.strip_prefix("qual:") {
        let matched: Vec<_> = model
            .all_beans()
            .into_iter()
            .filter(|b| b.name == qual || b.qualifiers.iter().any(|(q, _)| q == qual))
            .collect();
        if !matched.is_empty() {
            let lines: Vec<String> = matched
                .iter()
                .map(|b| {
                    format!(
                        "- `{}` ({}, scope `{}`)",
                        b.class_fqn,
                        b.stereotype.label(),
                        b.scope
                    )
                })
                .collect();
            out.documentation = Some(format!(
                "**Spring Bean Candidate** `{qual}`\n\n{}",
                lines.join("\n")
            ));
        }
    }

    out
}

fn complete_config_keys(
    model: &SpringProjectModel,
    meta_idx: &MetadataIndex,
    prefix: &str,
    active_profile: Option<&str>,
) -> Vec<CompletionItem> {
    let mut items = Vec::new();
    let mut seen = BTreeSet::new();
    let eff = model.effective_properties(active_profile);
    for p in eff.iter() {
        if (prefix.is_empty()
            || p.key
                .to_ascii_lowercase()
                .contains(&prefix.to_ascii_lowercase()))
            && seen.insert(p.key.clone())
        {
            items.push(CompletionItem {
                detail: Some(format!("= {} ({})", p.masked_value, p.source_profile)),
                ..CompletionItem::new(&p.key, CompletionKind::Property)
            });
        }
    }
    for m in meta_idx.complete(prefix, 40) {
        if seen.insert(m.name.clone()) {
            items.push(CompletionItem {
                detail: Some(short_java_type(&m.type_name)),
                documentation: Some(m.description.clone()),
                ..CompletionItem::new(&m.name, CompletionKind::Property)
            });
        }
    }
    items
}

fn resolve_yaml_line_key(text: &str, idx: &LineIndex, target_line: u32, leaf: &str) -> String {
    let target_start = idx.line_start_byte(target_line);
    let target_end = idx.line_end_byte(text, target_line);
    let target_indent = text[target_start..target_end]
        .bytes()
        .take_while(|b| *b == b' ')
        .count();
    let mut parts = vec![leaf.to_owned()];
    let mut cur_indent = target_indent;
    for l in (0..target_line).rev() {
        let ls = idx.line_start_byte(l);
        let le = idx.line_end_byte(text, l);
        let line = &text[ls..le];
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') || t == "---" {
            continue;
        }
        let ind = line.bytes().take_while(|b| *b == b' ').count();
        if ind < cur_indent
            && let Some((k, _)) = t.split_once(':')
        {
            parts.push(k.trim().to_owned());
            cur_indent = ind;
            if ind == 0 {
                break;
            }
        }
    }
    parts.reverse();
    parts.join(".")
}

fn resolve_yaml_prefix_for_completion(
    text: &str,
    idx: &LineIndex,
    target_line: u32,
    before_cursor: &str,
) -> String {
    let indent = before_cursor.bytes().take_while(|b| *b == b' ').count();
    let mut parts = Vec::new();
    let leaf = before_cursor.trim();
    if !leaf.is_empty() {
        parts.push(leaf.to_owned());
    }
    let mut cur_indent = indent;
    for l in (0..target_line).rev() {
        let ls = idx.line_start_byte(l);
        let le = idx.line_end_byte(text, l);
        let line = &text[ls..le];
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') || t == "---" {
            continue;
        }
        let ind = line.bytes().take_while(|b| *b == b' ').count();
        if ind < cur_indent
            && let Some((k, _)) = t.split_once(':')
        {
            parts.push(k.trim().to_owned());
            cur_indent = ind;
            if ind == 0 {
                break;
            }
        }
    }
    parts.reverse();
    parts.join(".")
}

fn short_java_type(t: &str) -> String {
    t.rsplit('.').next().unwrap_or(t).to_owned()
}

pub fn definition(
    cache: &mut ProjectCache,
    doc: &Document,
    at: Position,
    active_profile: Option<&str>,
    gates: HostFeatureGates,
) -> Vec<Location> {
    let Some(model) = cache.model_for_doc(&doc.path, &doc.language, &doc.text, active_profile) else {
        return Vec::new();
    };
    let Some(facts) = model.files.get(&doc.path) else {
        return Vec::new();
    };
    let mut out = Vec::new();

    // 1. Injection site -> resolved Bean definition(s)
    let mut bean_idx = None;
    for inj in &facts.injections {
        if position_contains(inj.range, at)
            || position_contains(inj.type_range, at)
            || inj
                .qualifier
                .as_ref()
                .is_some_and(|(_, qr)| position_contains(*qr, at))
        {
            let (_, targets) = bean_idx
                .get_or_insert_with(|| BeanLookupIndex::build(model, active_profile))
                .resolve(inj);
            for t in targets {
                out.push(SpringProjectModel::to_location(&t.file, t.range));
            }
            if !out.is_empty() {
                return out;
            }
        }
    }

    // 2. SpEL `@beanName` -> Bean definition
    for sp in &facts.spel_sites {
        for (bname, brange) in &sp.bean_refs {
            if position_contains(*brange, at) {
                for b in model.all_beans() {
                    if b.name == *bname {
                        out.push(SpringProjectModel::to_location(&b.file, b.name_range));
                    }
                }
                if !out.is_empty() {
                    return out;
                }
            }
        }
    }

    // 3. Spring Events -> bidirectional navigation (Java gated on host < 1.23 to avoid #9758 duplicate)
    if facts.is_kotlin || gates.emit_java_event_markers {
        for ev in &facts.event_sites {
            if position_contains(ev.range, at) {
                let wanted = match ev.kind {
                    EventKind::Publisher => EventKind::Listener,
                    EventKind::Listener => EventKind::Publisher,
                };
                for f in model.files.values() {
                    for other in &f.event_sites {
                        if other.kind == wanted && other.event_type == ev.event_type {
                            out.push(SpringProjectModel::to_location(&other.file, other.range));
                        }
                    }
                }
                if !out.is_empty() {
                    return out;
                }
            }
        }
    }

    // 4. Kotlin @Value / @ConditionalOnProperty -> config files (Java gated on host < 1.23 to avoid #9202 duplicate)
    for v in &facts.value_sites {
        if (facts.is_kotlin || (v.is_conditional_on_property && gates.emit_java_property_nav))
            && position_contains(v.key_range, at)
            && let Some(key) = &v.prop_key
        {
            let rk = normalize_relaxed_key(key);
            for cf in model.all_config_files() {
                for e in &cf.entries {
                    if e.relaxed_key == rk {
                        out.push(SpringProjectModel::to_location(&cf.path, e.key_range));
                    }
                }
            }
            if !out.is_empty() {
                return out;
            }
        }
    }

    // 5. YAML/Properties -> Kotlin @Value or @ConfigurationProperties (Java gated on host < 1.23 to avoid #9202 duplicate)
    if let Some(cf) = &facts.config_file
        && let Some(entry) = config_entry_at(cf, at)
        && position_contains(entry.key_range, at)
    {
        for cls in model.all_config_prop_classes() {
            if !cls.file.ends_with(".java") || gates.emit_java_property_nav {
                for field in &cls.fields {
                    if normalize_relaxed_key(&field.full_key) == entry.relaxed_key {
                        out.push(SpringProjectModel::to_location(&cls.file, field.range));
                    }
                }
            }
        }
        for f in model.files.values() {
            if f.is_kotlin {
                for v in &f.value_sites {
                    if v.prop_key
                        .as_deref()
                        .is_some_and(|k| normalize_relaxed_key(k) == entry.relaxed_key)
                    {
                        out.push(SpringProjectModel::to_location(&v.file, v.key_range));
                    }
                }
            }
        }
    }

    out
}

pub fn line_markers(
    cache: &mut ProjectCache,
    doc: &Document,
    active_profile: Option<&str>,
) -> Vec<LineMarker> {
    let Some(model) = cache.model_for_doc(&doc.path, &doc.language, &doc.text, active_profile) else {
        return Vec::new();
    };
    let Some(facts) = model.files.get(&doc.path) else {
        return Vec::new();
    };
    let mut markers = Vec::new();
    let mut marked_lines = BTreeSet::new();

    // Only WebFlux and @HttpExchange endpoints (never duplicate OpenIDEA's MVC gutter icon!)
    for ep in &facts.endpoints {
        if matches!(ep.kind, EndpointKind::WebFlux | EndpointKind::HttpExchange)
            && marked_lines.insert(ep.line)
        {
            markers.push(LineMarker {
                line: ep.line,
                icon: Some("icons/marker_endpoint.svg".into()),
                tooltip: format!(
                    "{} · {} {}",
                    ep.kind.framework_label(),
                    ep.methods.join(","),
                    ep.full_path
                ),
                target: None,
            });
        }
    }

    for sch in &facts.scheduled_sites {
        if marked_lines.insert(sch.line) {
            let desc = sch
                .cron
                .as_deref()
                .map(|c| {
                    let ex = crate::spel_cron::parse_and_explain_cron(c);
                    if ex.valid {
                        ex.summary_en
                    } else {
                        c.to_owned()
                    }
                })
                .unwrap_or_else(|| "Scheduled Spring task".into());
            markers.push(LineMarker {
                line: sch.line,
                icon: Some("icons/marker_scheduled.svg".into()),
                tooltip: format!("@Scheduled: {desc}"),
                target: None,
            });
        }
    }

    let entities = (!facts.repositories.is_empty()).then(|| model.all_entities());
    for repo in &facts.repositories {
        if marked_lines.insert(repo.line) {
            let entity_loc = entities
                .as_deref()
                .unwrap_or_default()
                .iter()
                .find(|e| e.name == repo.entity_type)
                .map(|e| SpringProjectModel::to_location(&e.file, e.range));
            markers.push(LineMarker {
                line: repo.line,
                icon: Some("icons/marker_data.svg".into()),
                tooltip: format!("Spring Data {}<{}>", repo.base_interface, repo.entity_type),
                target: entity_loc,
            });
        }
    }

    markers
}

pub fn code_actions(
    cache: &mut ProjectCache,
    doc: &Document,
    selection: Range,
    active_profile: Option<&str>,
) -> Vec<CodeAction> {
    let Some(model) = cache.model_for_doc(&doc.path, &doc.language, &doc.text, active_profile) else {
        return Vec::new();
    };
    let Some(facts) = model.files.get(&doc.path) else {
        return Vec::new();
    };
    let mut actions = Vec::new();

    // 1. Convert @Autowired field injection -> constructor injection
    if doc.language == "java"
        && facts
            .injections
            .iter()
            .any(|i| i.kind == crate::model::InjectionKind::Field)
        && let Some(edits) = convert_field_injection_to_constructor_at(&doc.text, selection.start)
    {
        actions.push(CodeAction {
            title: "Spring: Convert @Autowired field injection to constructor injection".into(),
            kind: Some("refactor.rewrite".into()),
            preferred: true,
            edits: vec![(doc.path.clone(), edits)],
            data: None,
        });
    }

    // 2. Ambiguous Bean injection -> interactive @Qualifier picker
    let selected_injections: Vec<_> = facts
        .injections
        .iter()
        .filter(|inj| inj.line == selection.start.line)
        .collect();
    if !selected_injections.is_empty() {
        let bean_idx = BeanLookupIndex::build(model, active_profile);
        for inj in selected_injections {
            let (status, targets) = bean_idx.resolve(inj);
            if status == WiringStatus::Ambiguous && targets.len() > 1 {
                actions.push(CodeAction {
                    title: format!(
                        "Spring: Add @Qualifier for `{}` ({} candidates)…",
                        inj.field_or_param_name,
                        targets.len()
                    ),
                    kind: Some("quickfix".into()),
                    preferred: true,
                    edits: Vec::new(),
                    data: Some(format!("pick-qualifier:{}", inj.line)),
                });
            }
        }
    }

    // 3. @Transactional / @Async on private method -> change to public
    for issue in &facts.proxy_issues {
        if issue.line == selection.start.line
            && issue.kind == crate::model::ProxyIssueKind::PrivateMethod
            && let Some(mod_range) = issue.modifier_range
        {
            actions.push(CodeAction {
                title: format!(
                    "Spring: Change `{}` visibility from `private` to `public`",
                    issue.method_name
                ),
                kind: Some("quickfix".into()),
                preferred: true,
                edits: vec![(
                    doc.path.clone(),
                    vec![TextEdit {
                        range: mod_range,
                        text: "public".into(),
                    }],
                )],
                data: None,
            });
        }
    }

    // 4. Config deprecated property replacement or fuzzy typo fix
    if let Some(cf) = &facts.config_file {
        let meta_idx = model.metadata_index();
        if let Some(entry) = config_entry_at(cf, selection.start) {
            if let Some(meta) = meta_idx.get(&entry.key)
                && meta.deprecated
                && let Some(repl) = &meta.replacement
                && doc.language == "properties"
            {
                actions.push(CodeAction {
                    title: format!(
                        "Spring Boot: Replace deprecated `{}` with `{repl}`",
                        entry.key
                    ),
                    kind: Some("quickfix".into()),
                    preferred: true,
                    edits: vec![(
                        doc.path.clone(),
                        vec![TextEdit {
                            range: entry.key_range,
                            text: repl.clone(),
                        }],
                    )],
                    data: None,
                });
            } else if meta_idx.get(&entry.key).is_none()
                && !MetadataIndex::is_known_dynamic_prefix(&entry.key)
                && let Some(sug) = meta_idx.suggest_similar(&entry.key)
                && doc.language == "properties"
            {
                actions.push(CodeAction {
                    title: format!("Spring Boot: Replace with `{}`", sug.name),
                    kind: Some("quickfix".into()),
                    preferred: true,
                    edits: vec![(
                        doc.path.clone(),
                        vec![TextEdit {
                            range: entry.key_range,
                            text: sug.name.clone(),
                        }],
                    )],
                    data: None,
                });
            }
        }

        // Offer conversion only when it succeeds; resolve opens a new editable preview instead
        // of replacing a .yml file with Properties syntax (or vice versa).
        if doc.language == "yaml" || doc.path.ends_with(".yml") || doc.path.ends_with(".yaml") {
            if yaml_to_properties(&doc.text).is_ok() {
                actions.push(CodeAction {
                    title: "Spring Boot: Convert YAML to .properties format".into(),
                    kind: Some("refactor".into()),
                    preferred: false,
                    edits: Vec::new(),
                    data: Some("convert-config:properties".into()),
                });
            }
        } else if doc.language == "properties" && properties_to_yaml(&doc.text).is_ok() {
            actions.push(CodeAction {
                title: "Spring Boot: Convert .properties to YAML format".into(),
                kind: Some("refactor".into()),
                preferred: false,
                edits: Vec::new(),
                data: Some("convert-config:yaml".into()),
            });
        }
    }

    actions
}

pub fn resolve_code_action(
    cache: &mut ProjectCache,
    doc: &Document,
    mut action: CodeAction,
    active_profile: Option<&str>,
) -> Result<CodeAction, Error> {
    let Some(data) = action.data.as_deref() else {
        return Ok(action);
    };
    if let Some(target) = data.strip_prefix("convert-config:") {
        let (converted, target_ext, target_lang) = match target {
            "properties" => (
                yaml_to_properties(&doc.text).map_err(Error::Invalid)?,
                "properties",
                "properties",
            ),
            "yaml" => (
                properties_to_yaml(&doc.text).map_err(Error::Invalid)?,
                "yml",
                "yaml",
            ),
            _ => return Err(Error::Invalid("Unknown config conversion target".into())),
        };
        let base_name = doc
            .path
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("application")
            .split('.')
            .next()
            .unwrap_or("application");
        let file_name = format!("{base_name}.converted.{target_ext}");
        host::open_content_tab(&ContentTab {
            key: format!("spring-convert:{file_name}"),
            title: file_name.clone(),
            file_name: Some(file_name),
            language: Some(target_lang.into()),
            content: converted,
            read_only: false,
            actions: Vec::new(),
        })?;
        action.edits.clear();
        return Ok(action);
    }
    if let Some(line_str) = data.strip_prefix("pick-qualifier:")
        && let Ok(target_line) = line_str.parse::<u32>()
    {
        let Some(model) = cache.model_for_doc(&doc.path, &doc.language, &doc.text, active_profile)
        else {
            return Err(Error::Cancelled);
        };
        let Some(facts) = model.files.get(&doc.path) else {
            return Err(Error::Cancelled);
        };
        let Some(inj) = facts.injections.iter().find(|i| i.line == target_line) else {
            return Err(Error::Cancelled);
        };
        let bean_idx = BeanLookupIndex::build(model, active_profile);
        let (_, targets) = bean_idx.resolve(inj);
        if targets.is_empty() {
            return Err(Error::Cancelled);
        }
        let items: Vec<PickItem> = targets
            .iter()
            .map(|t| PickItem::new(&t.bean_name, &t.bean_name).description(&t.class_name))
            .collect();
        let chosen = host::pick_at("Select Bean Qualifier", &doc.path, target_line, &items)
            .or_else(|_| host::pick("Select Bean Qualifier", &items))?;
        let Some(bean_name) = chosen else {
            return Err(Error::Cancelled);
        };
        let line_idx = LineIndex::new(&doc.text);
        let ls = line_idx.line_start_byte(target_line);
        let indent: String = doc.text[ls..]
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        let insert_pos = line_idx.byte_to_pos(&doc.text, ls);
        action.edits = vec![(
            doc.path.clone(),
            vec![TextEdit {
                range: Range::new(insert_pos, insert_pos),
                text: format!("{indent}@Qualifier(\"{bean_name}\")\n"),
            }],
        )];
    }
    Ok(action)
}
