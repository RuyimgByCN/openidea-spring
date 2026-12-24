use crate::data_jpa::parse_derived_query;
use crate::endpoints::{join_context_path, resolve_base_url};
use crate::index::{BeanLookupIndex, ProjectCache, bean_matches_profile};
use crate::model::{EndpointKind, SpringProjectModel, WiringStatus};
use crate::parser_config::config_entry_at;
use crate::spel_cron::{parse_and_explain_cron, validate_spel};
use crate::text_util::{normalize_relaxed_key, position_contains, profile_expression_matches};
use openidea_plugin::hover::{Document, Hover};
use openidea_plugin::hover_append::HoverDocumentation;
use openidea_plugin::inlay_hints::{InlayHint, InlayKind};
use openidea_plugin::{Position, Range};
use std::collections::{BTreeSet, HashMap};

#[derive(Clone, Copy, Debug)]
pub struct InlayPrefs {
    pub enabled: bool,
    pub value_hints: bool,
    pub bean_hints: bool,
    pub endpoint_hints: bool,
    pub cron_hints: bool,
}

impl Default for InlayPrefs {
    fn default() -> Self {
        Self {
            enabled: true,
            value_hints: true,
            bean_hints: true,
            endpoint_hints: true,
            cron_hints: true,
        }
    }
}

pub fn hover(
    cache: &mut ProjectCache,
    doc: &Document,
    at: Position,
    active_profile: Option<&str>,
    is_zh: bool,
) -> Option<Hover> {
    let model = cache.model_for_doc(&doc.path, &doc.language, &doc.text, active_profile)?;
    let facts = model.files.get(&doc.path)?;

    // 1. Config file hover: rich Spring Boot documentation + effective values across profiles.
    // Build the project-wide config context only when the caret actually targets a property.
    if let Some(cf) = &facts.config_file
        && let Some(entry) = config_entry_at(cf, at)
    {
        let eff = model.effective_properties(active_profile);
        let meta_idx = model.metadata_index();
        for ph in &entry.placeholders {
            if position_contains(ph.full_range, at) {
                let rk = normalize_relaxed_key(&ph.key);
                let resolved = eff
                    .iter()
                    .find(|p| p.relaxed_key == rk)
                    .map(|p| format!("`{}` ({})", p.masked_value, p.source_profile))
                    .or_else(|| {
                        ph.default_value
                            .as_ref()
                            .map(|d| format!("`{d}` (default)"))
                    })
                    .unwrap_or_else(|| "*unresolved*".into());
                return Some(
                    Hover::new(format!(
                        "**Spring Placeholder** `${{{}}}`\n\nEffective value: {resolved}",
                        ph.key
                    ))
                    .range(ph.full_range),
                );
            }
        }
        let mut md = format!("**Spring Boot Property** `{}`\n\n", entry.key);
        if let Some(meta) = meta_idx.get(&entry.key) {
            md.push_str(&format!("Type: `{}`\n\n", meta.type_name));
            if let Some(def) = &meta.default_value {
                md.push_str(&format!("Default: `{def}`\n\n"));
            }
            if !meta.description.is_empty() {
                md.push_str(&format!("{}\n\n", meta.description));
            }
            if meta.deprecated {
                let repl = meta
                    .replacement
                    .as_deref()
                    .map(|r| format!(" → replace with `{r}`"))
                    .unwrap_or_default();
                md.push_str(&format!("> **Deprecated**{repl}\n\n"));
            }
        }
        if let Some(e) = eff.iter().find(|p| p.relaxed_key == entry.relaxed_key) {
            md.push_str(&format!(
                "Active (`{}`): `{}`",
                active_profile.unwrap_or("default"),
                e.masked_value
            ));
            if !e.overridden_from.is_empty() {
                md.push_str(&format!(" *(overrides {})*", e.overridden_from.join(", ")));
            }
        }
        return Some(Hover::new(md).range(entry.key_range));
    }

    // 2. @Scheduled Cron hover
    for sch in &facts.scheduled_sites {
        if let (Some(cron), Some(crange)) = (&sch.cron, sch.cron_range)
            && position_contains(crange, at)
        {
            let ex = parse_and_explain_cron(cron);
            if ex.valid {
                let summary = if is_zh {
                    &ex.summary_zh
                } else {
                    &ex.summary_en
                };
                let fields_md: Vec<String> = ex
                    .fields
                    .iter()
                    .map(|(k, v)| format!("- **{k}**: `{v}`"))
                    .collect();
                return Some(
                    Hover::new(format!(
                        "**Spring Cron** `{cron}`\n\n{summary}\n\n{}",
                        fields_md.join("\n")
                    ))
                    .range(crange),
                );
            } else if let Some(err) = ex.error {
                return Some(Hover::new(format!("**Invalid Spring Cron**: {err}")).range(crange));
            }
        }
    }

    // 3. SpEL hover
    for sp in &facts.spel_sites {
        if position_contains(sp.range, at) {
            let v = validate_spel(&sp.expr);
            let msg = if v.valid {
                format!(
                    "**Spring Expression Language (SpEL)**\n\n`{}`\n\n{}",
                    sp.expr, v.summary
                )
            } else {
                format!("**Invalid SpEL**: {}", v.error.unwrap_or_default())
            };
            return Some(Hover::new(msg).range(sp.range));
        }
    }

    // 4. @Value hover
    for v in &facts.value_sites {
        if position_contains(v.full_range, at)
            && let Some(key) = &v.prop_key
        {
            let rk = normalize_relaxed_key(key);
            let eff = model.effective_properties(active_profile);
            let meta_idx = model.metadata_index();
            let resolved = eff
                .iter()
                .find(|p| p.relaxed_key == rk)
                .map(|p| {
                    format!(
                        "`{}` (from `{}` [{}])",
                        p.masked_value, p.source_file, p.source_profile
                    )
                })
                .or_else(|| v.default_value.as_ref().map(|d| format!("`{d}` (default)")))
                .unwrap_or_else(|| "*not defined in active profile*".into());
            let doc_desc = meta_idx
                .get(key)
                .map(|m| format!("\n\n{}", m.description))
                .unwrap_or_default();
            return Some(
                Hover::new(format!(
                    "**Spring Property** `{key}`\n\nEffective (`{}`): {resolved}{doc_desc}",
                    active_profile.unwrap_or("default")
                ))
                .range(v.full_range),
            );
        }
    }

    // 5. Injection site hover. Reuse one project type index instead of scanning all beans per lookup.
    if let Some(inj) = facts
        .injections
        .iter()
        .find(|inj| position_contains(inj.range, at) || position_contains(inj.type_range, at))
    {
        let bean_idx = BeanLookupIndex::build(model, active_profile);
        let (status, targets) = bean_idx.resolve(inj);
        let target_list: Vec<String> = targets
            .iter()
            .map(|t| {
                format!(
                    "- `{}` (`{}`){}",
                    t.bean_name,
                    t.class_name,
                    if t.is_primary { " **[Primary]**" } else { "" }
                )
            })
            .collect();
        let md = match status {
            WiringStatus::Resolved => format!(
                "**Spring Autowired Dependency**\n\nTarget bean:\n{}",
                target_list.join("\n")
            ),
            WiringStatus::Ambiguous => format!(
                "**Ambiguous Spring Dependency** ({} candidates)\n\n{}",
                targets.len(),
                target_list.join("\n")
            ),
            WiringStatus::Missing => {
                let sem = openidea_plugin::host::project_of(&doc.path)
                    .and_then(|p| p.lsp_hover_info(&doc.path, at).ok().flatten())
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                match sem {
                    Some(info) => format!(
                        "**External / Unindexed Spring Dependency** `{}`\n\n---\n{info}",
                        inj.target_type
                    ),
                    None => format!(
                        "**Unresolved Spring Dependency**: no bean matching `{}`",
                        inj.target_type
                    ),
                }
            }
            WiringStatus::OptionalMissing => {
                format!(
                    "**Optional Spring Dependency**: `{}` (no candidates)",
                    inj.target_type
                )
            }
        };
        return Some(Hover::new(md).range(inj.type_range));
    }

    // 6. Bean class / @Bean method hover
    for b in &facts.beans {
        if position_contains(b.name_range, at) {
            let bean_idx = BeanLookupIndex::build(model, active_profile);
            let inj_count = model
                .files
                .values()
                .flat_map(|f| f.injections.iter())
                .filter(|i| crate::index::bean_matches_type(b, &i.target_type))
                .filter(|i| {
                    let (_, ts) = bean_idx.resolve(i);
                    ts.iter().any(|t| t.bean_id == b.id)
                })
                .count();
            let mut md = format!(
                "**Spring Bean** `{}` · {}\n\n- Class: `{}`\n- Scope: `{}`\n- Injected by: {} site(s)",
                b.name,
                b.stereotype.label(),
                b.class_fqn,
                b.scope,
                inj_count
            );
            if b.is_primary {
                md.push_str("\n- `@Primary`");
            }
            if !b.profiles.is_empty() {
                md.push_str(&format!("\n- Profiles: `{}`", b.profiles.join(", ")));
            }
            if !b.conditions.is_empty() {
                md.push_str(&format!("\n- Conditions: `{}`", b.conditions.join("`, `")));
            }
            return Some(Hover::new(md).range(b.name_range));
        }
    }

    // 7. Endpoint hover (resolved full URL)
    for ep in &facts.endpoints {
        if position_contains(ep.range, at) {
            let (base_host, ctx_path) = resolve_base_url(model, active_profile);
            let full = join_context_path(&ctx_path, &ep.full_path);
            let url = format!("{base_host}{full}");
            return Some(
                Hover::new(format!(
                    "**{} Endpoint**\n\n`{} {full}`\n\nResolved URL: `{url}`",
                    ep.kind.framework_label(),
                    ep.methods.join(", ")
                ))
                .range(ep.range),
            );
        }
    }

    // 8. Spring Data Derived Query hover (JPQL preview!)
    for repo in &facts.repositories {
        for m in &repo.methods {
            if position_contains(m.name_range, at)
                && let Some(ast) = parse_derived_query(&m.name)
            {
                let jpql = ast.to_jpql_preview(&repo.entity_type);
                return Some(
                    Hover::new(format!(
                        "**Spring Data Derived Query** (`{}`)\n\n```sql\n{jpql}\n```",
                        repo.entity_type
                    ))
                    .range(m.name_range),
                );
            }
        }
    }

    None
}

pub fn inlay_hints(
    cache: &mut ProjectCache,
    doc: &Document,
    range: Range,
    active_profile: Option<&str>,
    prefs: InlayPrefs,
    is_zh: bool,
) -> Vec<InlayHint> {
    if !prefs.enabled {
        return Vec::new();
    }
    let Some(model) = cache.model_for_doc(&doc.path, &doc.language, &doc.text, active_profile) else {
        return Vec::new();
    };
    let Some(facts) = model.files.get(&doc.path) else {
        return Vec::new();
    };
    let mut hints = Vec::new();

    if prefs.value_hints {
        let visible_values: Vec<_> = facts
            .value_sites
            .iter()
            .filter(|v| v.line >= range.start.line && v.line <= range.end.line)
            .collect();
        if !visible_values.is_empty() {
            let eff = model.effective_properties(active_profile);
            let eff_by_key: HashMap<&str, _> =
                eff.iter().map(|p| (p.relaxed_key.as_str(), p)).collect();
            for v in visible_values {
                if let Some(key) = &v.prop_key {
                    let rk = normalize_relaxed_key(key);
                    let val = eff_by_key
                        .get(rk.as_str())
                        .map(|p| format!("= {} [{}]", p.masked_value, p.source_profile))
                        .or_else(|| v.default_value.as_ref().map(|d| format!("= {d} [default]")));
                    if let Some(label) = val {
                        hints.push(
                            InlayHint::new(v.full_range.end, label)
                                .kind(InlayKind::Other)
                                .tooltip(format!("Resolved value of `{key}`"))
                                .padding_left(),
                        );
                    }
                }
            }
        }
    }

    if prefs.bean_hints {
        let visible_injections: Vec<_> = facts
            .injections
            .iter()
            .filter(|inj| inj.line >= range.start.line && inj.line <= range.end.line)
            .collect();
        if !visible_injections.is_empty() {
            let bean_idx = BeanLookupIndex::build(model, active_profile);
            if bean_idx.has_beans() {
                for inj in visible_injections {
                    let (status, targets) = bean_idx.resolve(inj);
                    if status == WiringStatus::Resolved
                        && let Some(t) = targets.first()
                        && t.class_name != inj.target_type
                    {
                        hints.push(
                            InlayHint::new(inj.range.end, format!("→ {}", t.class_name))
                                .kind(InlayKind::Type)
                                .tooltip(format!(
                                    "Injected bean `{}` ({})",
                                    t.bean_name, t.class_name
                                ))
                                .padding_left(),
                        );
                    }
                }
            }
        }
    }

    if prefs.endpoint_hints {
        let visible_endpoints: Vec<_> = facts
            .endpoints
            .iter()
            .filter(|ep| {
                ep.line >= range.start.line
                    && ep.line <= range.end.line
                    && ep.kind != EndpointKind::FeignClient
            })
            .collect();
        if !visible_endpoints.is_empty() {
            let (_, ctx_path) = resolve_base_url(model, active_profile);
            for ep in visible_endpoints {
                let full = join_context_path(&ctx_path, &ep.full_path);
                if full != ep.raw_path {
                    hints.push(
                        InlayHint::new(ep.range.end, format!("{} {full}", ep.methods.join("|")))
                            .kind(InlayKind::Other)
                            .tooltip("Full resolved Spring endpoint path")
                            .padding_left(),
                    );
                }
            }
        }
    }

    if prefs.cron_hints {
        for sch in &facts.scheduled_sites {
            if sch.line < range.start.line || sch.line > range.end.line {
                continue;
            }
            if let (Some(cron), Some(crange)) = (&sch.cron, sch.cron_range) {
                let ex = parse_and_explain_cron(cron);
                if ex.valid {
                    let s = if is_zh { ex.summary_zh } else { ex.summary_en };
                    hints.push(
                        InlayHint::new(crange.end, format!("⏱ {s}"))
                            .kind(InlayKind::Other)
                            .tooltip(format!("Spring Cron `{cron}`"))
                            .padding_left(),
                    );
                }
            }
        }
    }

    let _ = SpringProjectModel::to_location;
    hints
}

fn contains_whole_token(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(needle) {
        let pos = start + rel;
        let end = pos + needle.len();
        let left_ok = pos == 0 || !is_ident_byte(bytes[pos - 1]);
        let right_ok = end == bytes.len() || !is_ident_byte(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        start = pos + needle.len().max(1);
    }
    false
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn extract_placeholder_keys(text: &str) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut rest = text;
    while let Some(idx) = rest.find("${") {
        let after = &rest[idx + 2..];
        let Some(end) = after.find('}') else {
            break;
        };
        let inner = &after[..end];
        let (key, default_val) = match inner.split_once(':') {
            Some((k, d)) => (k.trim(), Some(d.trim().to_owned())),
            None => (inner.trim(), None),
        };
        if !key.is_empty()
            && key.len() <= 160
            && key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
            && seen.insert(key.to_owned())
        {
            out.push((key.to_owned(), default_val));
        }
        rest = &after[end + 1..];
    }
    out
}

fn extract_profile_expressions(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut rest = text;
    while let Some(idx) = rest.find("@Profile") {
        let after = rest[idx + "@Profile".len()..].trim_start();
        let Some(after_paren) = after.strip_prefix('(') else {
            rest = &rest[idx + "@Profile".len()..];
            continue;
        };
        let Some(close) = after_paren.find(')') else {
            break;
        };
        let args = &after_paren[..close];
        let mut cursor = args;
        while let Some(q1) = cursor.find('"') {
            let after_q1 = &cursor[q1 + 1..];
            let Some(q2) = after_q1.find('"') else {
                break;
            };
            let expr = after_q1[..q2].trim();
            if !expr.is_empty() && seen.insert(expr.to_owned()) {
                out.push(expr.to_owned());
            }
            cursor = &after_q1[q2 + 1..];
        }
        rest = &after_paren[close + 1..];
    }
    out
}

/// Deferred augmentation of native LSP hover documentation (API 1.26 `HoverAppendProvider`).
pub fn append_hover(
    cache: &ProjectCache,
    doc: &HoverDocumentation,
    root: Option<&str>,
    active_profile: Option<&str>,
) -> Option<String> {
    if !matches!(doc.language.as_str(), "java" | "kotlin") || doc.value.trim().is_empty() {
        return None;
    }
    let model = root
        .and_then(|r| cache.projects.get(r))
        .or_else(|| cache.projects.values().next())?;

    let active_label = active_profile.unwrap_or("default");
    let mut lines: Vec<String> = Vec::new();

    // 1. Resolve `${...}` property placeholders mentioned in native hover (e.g. `@Value("${...}")`)
    let placeholders = extract_placeholder_keys(&doc.value);
    if !placeholders.is_empty() {
        let eff = model.effective_properties(active_profile);
        let meta_idx = model.metadata_index();
        for (key, default_val) in placeholders.into_iter().take(3) {
            let rk = normalize_relaxed_key(&key);
            let resolved = eff
                .iter()
                .find(|p| p.relaxed_key == rk)
                .map(|p| {
                    format!(
                        "`{}` *(from `{}` [{}])*",
                        p.masked_value, p.source_file, p.source_profile
                    )
                })
                .or_else(|| default_val.as_deref().map(|d| format!("`{d}` *(default)*")))
                .or_else(|| {
                    meta_idx
                        .get(&key)
                        .and_then(|m| m.default_value.as_deref())
                        .map(|d| format!("`{d}` *(metadata default)*"))
                })
                .unwrap_or_else(|| "*unresolved*".to_owned());
            lines.push(format!(
                "- **Spring Property** `{key}` (`{active_label}`): {resolved}"
            ));
        }
    }

    // 2. Evaluate `@Profile(...)` expressions mentioned in native hover
    let profiles = extract_profile_expressions(&doc.value);
    if !profiles.is_empty() {
        let matched = profiles
            .iter()
            .any(|expr| profile_expression_matches(expr, active_profile));
        let status = if matched { "active" } else { "inactive" };
        lines.push(format!(
            "- **Spring Profile** `@Profile({})`: **{status}** for `{active_label}`",
            profiles.join(", ")
        ));
    }

    // 3. Identify known indexed Spring Beans referenced by FQN or class name in native hover
    let mut matched_beans: Vec<(bool, &crate::model::BeanDef)> = Vec::new();
    let mut seen_ids = BTreeSet::new();
    for bean in model.all_beans() {
        let fqn_hit =
            bean.class_fqn.len() >= 3 && contains_whole_token(&doc.value, &bean.class_fqn);
        let cls_hit =
            bean.class_name.len() >= 3 && contains_whole_token(&doc.value, &bean.class_name);
        if (fqn_hit || cls_hit) && seen_ids.insert(bean.id.clone()) {
            matched_beans.push((fqn_hit, bean));
        }
    }
    matched_beans.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.class_name.cmp(&b.1.class_name))
            .then_with(|| a.1.name.cmp(&b.1.name))
    });
    for (_, bean) in matched_beans.into_iter().take(3) {
        let mut details = vec![format!("{} `{}`", bean.stereotype.label(), bean.name)];
        if bean.is_primary {
            details.push("**[Primary]**".to_owned());
        }
        if !bean.scope.is_empty() && bean.scope != "singleton" {
            details.push(format!("scope `{}`", bean.scope));
        }
        if !bean.profiles.is_empty() {
            let status = if bean_matches_profile(bean, active_profile) {
                "active"
            } else {
                "inactive"
            };
            details.push(format!(
                "@Profile({}) — {status} for `{active_label}`",
                bean.profiles.join(", ")
            ));
        }
        lines.push(format!(
            "- **Spring Bean** `{}`: {}",
            bean.class_name,
            details.join(" · ")
        ));
    }

    if lines.is_empty() {
        None
    } else {
        Some(format!("#### Spring\n\n{}", lines.join("\n")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn config_hover_and_visible_inlays_keep_effective_values() {
        let mut cache = ProjectCache::default();
        cache.update_file_lazy(
            "/p",
            "/p/application.yml",
            "yaml",
            "server:\n  port: 9091\n",
        );
        let config_doc = Document {
            path: "/p/application.yml".into(),
            language: "yaml".into(),
            version: 1,
            text: "server:\n  port: 9091\n".into(),
        };
        let entry_at = cache.projects["/p"].files[&config_doc.path]
            .config_file
            .as_ref()
            .unwrap()
            .entries[0]
            .key_range
            .start;
        let config_hover = hover(&mut cache, &config_doc, entry_at, None, false).unwrap();
        assert!(config_hover.markdown.contains("server.port"));
        assert!(config_hover.markdown.contains("9091"));

        let java = "@Service class Svc { @Value(\"${server.port}\") int port; }";
        cache.update_file_lazy("/p", "/p/Svc.java", "java", java);
        let java_doc = Document {
            path: "/p/Svc.java".into(),
            language: "java".into(),
            version: 1,
            text: java.into(),
        };
        let value_line = cache.projects["/p"].files[&java_doc.path].value_sites[0].line;
        let prefs = InlayPrefs {
            enabled: true,
            value_hints: true,
            bean_hints: false,
            endpoint_hints: false,
            cron_hints: false,
        };
        let outside = Range::new(
            Position::new(value_line + 1, 0),
            Position::new(value_line + 2, 0),
        );
        assert!(inlay_hints(&mut cache, &java_doc, outside, None, prefs, false).is_empty());
        let visible = Range::new(Position::new(value_line, 0), Position::new(value_line, 80));
        let hints = inlay_hints(&mut cache, &java_doc, visible, None, prefs, false);
        assert_eq!(hints.len(), 1);
        assert!(hints[0].label.contains("9091"));
    }

    /// Run explicitly with `cargo test large_project_hover_benchmark -- --ignored --nocapture`.
    #[test]
    #[ignore = "performance benchmark"]
    fn large_project_hover_benchmark() {
        const FILES: usize = 1_200;
        let mut cache = ProjectCache::default();
        let mut first_text = String::new();
        for i in 0..FILES {
            let path = format!("/big/Svc{i:04}.java");
            let text = format!(
                "@Service public class Svc{i:04} {{ @Autowired Svc{:04} next; }}",
                (i + 1) % FILES
            );
            if i == 0 {
                first_text = text.clone();
            }
            cache.update_file_lazy("/big", &path, "java", &text);
        }
        let doc = Document {
            path: "/big/Svc0000.java".into(),
            language: "java".into(),
            version: 1,
            text: first_text,
        };
        let at = cache.projects["/big"].files[&doc.path].beans[0]
            .name_range
            .start;
        let started = Instant::now();
        let result = hover(&mut cache, &doc, at, None, false);
        assert!(result.is_some_and(|h| h.markdown.contains("Injected by: 1 site(s)")));
        eprintln!(
            "large-project bean hover: {FILES} files in {:?}",
            started.elapsed()
        );
    }
}
