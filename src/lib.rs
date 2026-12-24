pub mod boot_metadata;
pub mod console_rules;
pub mod data_jpa;
pub mod diagnostics;
pub mod endpoints;
pub mod hover_inlay;
pub mod index;
pub mod language_features;
pub mod model;
pub mod parser_config;
pub mod parser_java;
pub mod parser_xml;
pub mod providers;
pub mod runtime;
pub mod search;
pub mod spel_cron;
pub mod text_util;

use crate::console_rules::spring_console_rules;
use crate::data_jpa::{generate_jpa_entity_and_repo, parse_derived_query, validate_repository_method_indexed};
use crate::endpoints::{
    endpoints_for_host_provider, format_curl, join_context_path, resolve_base_url,
    unified_endpoints_for_panel,
};
use crate::hover_inlay::InlayPrefs;
use crate::index::{
    BeanLookupIndex, ProjectCache, bean_matches_profile, bootstrap_config_files,
    build_document_index_edges, detect_language_from_path, detect_starters, is_ignored_build_path,
    resolve_injection, scan_project, should_index_path,
};
use crate::model::{
    BeanStereotype, EndpointDef, EntityDef, HostApiVersion, HostFeatureGates, SpringProjectModel,
};
use crate::parser_config::{
    properties_to_yaml, render_effective_for_diff, resolve_effective_properties, yaml_to_properties,
};
use crate::parser_java::{
    convert_field_injection_to_constructor, convert_field_injection_to_constructor_at,
};
use crate::runtime::{
    RuntimeAppInstance, extract_runtime_mapping_paths, parse_actuator_urls, parse_port_range,
    probe_runtime_instances, render_service_details, render_services_view,
    set_runtime_logger_level, sync_datasource_to_openidea,
};
use crate::search::search_category;
use crate::spel_cron::{parse_and_explain_cron, validate_spel};
use crate::text_util::{LineIndex, path_within_root, position_contains, quoted_string_at};

use openidea_plugin::details::{Details, Tab};
use openidea_plugin::diagnostics::{Diagnostic, DiagnosticsProvider, Document as DiagnosticsDoc};
use openidea_plugin::endpoints::{Endpoint, EndpointsProvider};
use openidea_plugin::file_actions::{FileAction, FileActions};
use openidea_plugin::hover::{Document as HoverDoc, Hover, HoverProvider};
use openidea_plugin::hover_append::{HoverAppendProvider, HoverDocumentation};
use openidea_plugin::indexing::{Document as IndexDoc, DocumentIndexer, Edges};
use openidea_plugin::inlay_hints::{InlayHint, InlayHints};
use openidea_plugin::language_features::{
    Document as LangDoc, DocumentLink, GutterAction, Injection, Injections, LanguageFeatures,
};
use openidea_plugin::providers::{
    CodeAction, CompletionItem, CompletionList, CompletionResolveProvider, Document as ProviderDoc,
    InlineSuggestion, LineMarker, Providers, ResolvableCompletionItem, ResolvableCompletionList,
};
use openidea_plugin::search::{SearchPage, SearchProvider};
use openidea_plugin::views::{TabBadge, TabPlacement, View, ViewEvent, Viewport, Views, WebTab};
use openidea_plugin::{
    Appearance, CardAction, ConsoleLinkRule, ContentDiff, ContentTab, Context, DatabaseTableRef,
    DecorationColors, DecorationFont, DecorationFontStyle, Error, Event, EventKind,
    FontDecoration, Invocation, Location, NotificationAction, NotificationLevel, PickItem, Plugin,
    Position, Project, Range, RunAnything, RunAnythingItem, StatusItem, StatusMenuEntry,
    SubscriptionOptions, host, register_plugin,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};

const STORAGE_PROFILES_KEY: &str = "spring.activeProfiles";
const STORAGE_ACTUATOR_URLS_KEY: &str = "spring.customActuatorUrls";
const STORAGE_CONSOLE_HIGHLIGHT_KEY: &str = "spring.consoleHighlightOverride";
const STATUS_BAR_ID: &str = "spring-profile";

#[derive(Default)]
pub struct SpringPlugin {
    cache: ProjectCache,
    active_profiles: BTreeMap<String, String>,
    runtime_instances: Vec<RuntimeAppInstance>,
    custom_actuator_urls: Vec<String>,
    discovered_run_urls: Vec<String>,
    discovered_run_profiles: Vec<String>,
    console_highlight_override: Option<bool>,
    pending_panel_action: Option<Value>,
    last_project_root: Option<String>,
    webview_ready: bool,
    host_api: Option<HostApiVersion>,
    last_hotswap: Option<Value>,
    open_web_tabs: BTreeSet<String>,
    index_tasks: BTreeMap<String, host::Task>,
    cancelled_index_tasks: BTreeSet<String>,
}

fn is_valid_java_package(pkg: &str) -> bool {
    !pkg.is_empty()
        && pkg.split('.').all(|seg| {
            let mut chars = seg.chars();
            chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
}

fn infer_jpa_base_package(model: Option<&SpringProjectModel>) -> String {
    let pick_shortest = |iter: Vec<&str>| -> Option<String> {
        iter.into_iter()
            .map(str::trim)
            .filter(|p| is_valid_java_package(p))
            .min_by_key(|p| (p.split('.').count(), p.to_owned()))
            .map(str::to_owned)
    };
    if let Some(m) = model {
        let beans = m.all_beans();
        if let Some(boot_pkg) = pick_shortest(
            beans
                .iter()
                .filter(|b| b.stereotype == BeanStereotype::SpringBootApplication)
                .map(|b| b.package.as_str())
                .collect(),
        ) {
            return boot_pkg;
        }
        if let Some(any_pkg) = pick_shortest(beans.iter().map(|b| b.package.as_str()).collect()) {
            return any_pkg;
        }
    }
    "com.example.demo".to_owned()
}

fn effective_locale() -> String {
    match host::setting_string("language").as_deref() {
        Some("zh-CN") => "zh-CN".to_owned(),
        Some("en") => "en".to_owned(),
        _ => host::locale(),
    }
}

fn is_zh_locale(locale: &str) -> bool {
    locale.to_ascii_lowercase().starts_with("zh")
}

fn is_zh() -> bool {
    is_zh_locale(&effective_locale())
}

impl SpringPlugin {
    fn is_console_highlighting_enabled(&self) -> bool {
        self.console_highlight_override
            .unwrap_or_else(|| host::setting_bool("consoleHighlighting").unwrap_or(true))
    }

    fn sync_console_rules(&self) {
        if self.is_console_highlighting_enabled() {
            let _ = host::set_console_rules(&spring_console_rules());
            let links = vec![
                ConsoleLinkRule::new(
                    r#"https?://(localhost|127\.0\.0\.1|\[::1\]):[0-9]{1,5}[^\s"'<>]*"#,
                    "open-runtime-browser",
                )
                .tooltip("Open local Spring Boot URL in browser"),
            ];
            let _ = host::set_console_links(&links);
        } else {
            let _ = host::set_console_rules(&[]);
            let _ = host::set_console_links(&[]);
        }
    }

    fn restore_storage(&mut self) {
        if let Ok(Some(raw)) = host::storage::get(STORAGE_PROFILES_KEY)
            && let Ok(map) = serde_json::from_str::<BTreeMap<String, String>>(&raw)
        {
            self.active_profiles = map;
        }
        if let Ok(Some(raw)) = host::storage::get(STORAGE_ACTUATOR_URLS_KEY)
            && let Ok(urls) = serde_json::from_str::<Vec<String>>(&raw)
        {
            self.custom_actuator_urls = urls;
        }
        if let Ok(Some(raw)) = host::storage::get(STORAGE_CONSOLE_HIGHLIGHT_KEY) {
            self.console_highlight_override = match raw.as_str() {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            };
        }
    }

    fn persist_profiles(&self) {
        if let Ok(json_str) = serde_json::to_string(&self.active_profiles) {
            let _ = host::storage::set(STORAGE_PROFILES_KEY, &json_str);
        }
    }

    fn persist_custom_urls(&self) {
        if let Ok(json_str) = serde_json::to_string(&self.custom_actuator_urls) {
            let _ = host::storage::set(STORAGE_ACTUATOR_URLS_KEY, &json_str);
        }
    }

    fn persist_console_override(&self) {
        match self.console_highlight_override {
            Some(v) => {
                let _ = host::storage::set(
                    STORAGE_CONSOLE_HIGHLIGHT_KEY,
                    if v { "true" } else { "false" },
                );
            }
            None => {
                let _ = host::storage::delete(STORAGE_CONSOLE_HIGHLIGHT_KEY);
            }
        }
    }

    fn resolve_project(&mut self, ctx: Option<&Invocation<'_>>) -> Option<Project> {
        if let Some(c) = ctx
            && let Some(p) = c.project()
        {
            if let Ok(r) = p.root() {
                self.last_project_root = Some(r);
            }
            return Some(p);
        }
        if let Some(c) = ctx
            && let Some(ed) = c.editor()
            && let Some(p) = host::project_of(&ed.path())
        {
            if let Ok(r) = p.root() {
                self.last_project_root = Some(r);
            }
            return Some(p);
        }
        if let Some(p) = host::invoking_project() {
            if let Ok(r) = p.root() {
                self.last_project_root = Some(r);
            }
            return Some(p);
        }
        if let Ok(list) = host::projects()
            && let Some(first) = list.into_iter().next()
        {
            if let Ok(r) = first.root() {
                self.last_project_root = Some(r);
            }
            return Some(first);
        }
        None
    }

    fn current_root(&self) -> Option<String> {
        if let Some(r) = &self.last_project_root {
            return Some(r.clone());
        }
        self.cache.projects.keys().next().cloned()
    }

    fn active_profile_for_root(&self, root: Option<&str>) -> Option<String> {
        if let Some(r) = root
            && let Some(prof) = self.active_profiles.get(r)
            && !prof.trim().is_empty()
        {
            return Some(prof.clone());
        }
        host::setting_string("defaultProfile").filter(|s| !s.trim().is_empty())
    }

    fn detached_index_task_id(root: &str) -> String {
        let mut h: u64 = 0xcbf29ce484222325;
        for b in root.as_bytes() {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x100000001b3);
        }
        format!("spring-index-{h:016x}")
    }

    fn sync_detached_index_task(&mut self, root: &str) {
        let task_id = Self::detached_index_task_id(root);
        let is_partial = self
            .cache
            .projects
            .get(root)
            .is_some_and(|m| m.scan_partial);
        if is_partial && !self.cancelled_index_tasks.contains(&task_id) {
            if !self.index_tasks.contains_key(&task_id)
                && let Ok(task) = host::begin_detached_task(&task_id, "Indexing Spring project…")
            {
                self.index_tasks.insert(task_id.clone(), task);
            }
            if let Some(task) = self.index_tasks.get(&task_id) {
                let done = self
                    .cache
                    .projects
                    .get(root)
                    .map_or(0, |m| m.files.len() as u32);
                task.report(done, None, Some("Partial index — continuing on next pass"));
            }
        } else {
            self.index_tasks.remove(&task_id);
        }
    }

    fn ensure_project_scanned(
        &mut self,
        project: &Project,
        force: bool,
        show_task: bool,
    ) -> String {
        let root = project
            .root()
            .unwrap_or_else(|_| self.last_project_root.clone().unwrap_or_default());
        self.last_project_root = Some(root.clone());
        let task_id = Self::detached_index_task_id(&root);
        if force {
            self.cancelled_index_tasks.remove(&task_id);
        }
        let needs_scan = force || self.cache.projects.get(&root).is_none_or(|m| !m.scanned);
        if needs_scan {
            let prof = self.active_profile_for_root(Some(&root));
            scan_project(&mut self.cache, project, prof.as_deref(), show_task, force);
            self.sync_detached_index_task(&root);
        }
        root
    }

    fn ensure_active_scanned(
        &mut self,
        ctx: Option<&Invocation<'_>>,
        force: bool,
        show_task: bool,
    ) -> Option<String> {
        if let Some(project) = self.resolve_project(ctx) {
            Some(self.ensure_project_scanned(&project, force, show_task))
        } else {
            self.current_root()
        }
    }

    fn refresh_open_line_markers(&self, ctx: Option<&Invocation<'_>>, root: Option<&str>) {
        let ctx_proj = ctx.and_then(|c| c.project());
        if let Some(ref proj) = ctx_proj {
            let matches_root = root.is_none_or(|r| proj.root().ok().as_deref() == Some(r));
            if matches_root {
                let _ = proj.refresh_line_markers(None);
                return;
            }
        }
        if let Ok(projects) = host::projects() {
            let target = root.and_then(|r| {
                projects
                    .iter()
                    .find(|p| p.root().ok().as_deref() == Some(r))
            });
            if let Some(proj) = target.or(ctx_proj.as_ref()).or_else(|| projects.first()) {
                let _ = proj.refresh_line_markers(None);
            }
        }
    }

    fn format_badge_count(n: usize) -> String {
        if n > 99 {
            "99+".to_owned()
        } else {
            n.to_string()
        }
    }

    fn sanitize_badge_tooltip(s: &str) -> String {
        let mut out = String::new();
        for ch in s.chars().filter(|c| !c.is_control()) {
            if out.len() + ch.len_utf8() > 128 {
                break;
            }
            out.push(ch);
        }
        out
    }

    fn sync_web_tab_badges(&self, root: Option<&str>) {
        if self.open_web_tabs.is_empty() {
            return;
        }
        let active = self.active_profile_for_root(root);
        for key in &self.open_web_tabs {
            match key.as_str() {
                "spring:runtime" => {
                    if !self.runtime_instances.is_empty() {
                        let count = Self::format_badge_count(self.runtime_instances.len());
                        let tooltip = Self::sanitize_badge_tooltip(&format!(
                            "{} live instance(s)",
                            self.runtime_instances.len()
                        ));
                        let _ = host::set_web_tab_badge(
                            "spring-tab",
                            key,
                            TabBadge::Success,
                            Some(&count),
                            Some(&tooltip),
                        );
                    } else {
                        let _ = host::set_web_tab_badge(
                            "spring-tab",
                            key,
                            TabBadge::None,
                            None,
                            None,
                        );
                    }
                }
                "spring:config" => {
                    if let Some(profile) = active.as_deref().filter(|s| !s.is_empty()) {
                        let clean: String = profile.chars().filter(|c| !c.is_control()).collect();
                        let short_raw: String = clean.chars().take(4).collect();
                        let short = if short_raw.is_empty() {
                            String::new()
                        } else if short_raw.bytes().all(|b| b.is_ascii_digit()) {
                            format!("p{short_raw}").chars().take(4).collect()
                        } else {
                            short_raw
                        };
                        let tooltip =
                            Self::sanitize_badge_tooltip(&format!("Active profile: {clean}"));
                        let _ = host::set_web_tab_badge(
                            "spring-tab",
                            key,
                            TabBadge::Accent,
                            (!short.is_empty()).then_some(short.as_str()),
                            (!tooltip.is_empty()).then_some(tooltip.as_str()),
                        );
                    } else {
                        let _ = host::set_web_tab_badge(
                            "spring-tab",
                            key,
                            TabBadge::None,
                            None,
                            None,
                        );
                    }
                }
                "spring:beans" => {
                    let issues = root
                        .and_then(|r| self.cache.projects.get(r))
                        .map(|model| {
                            let bidx = BeanLookupIndex::build(model, active.as_deref());
                            let mut count = model.cycles.len();
                            if bidx.has_beans() {
                                for inj in model.files.values().flat_map(|f| f.injections.iter()) {
                                    let (status, _) = bidx.resolve(inj);
                                    if matches!(status, crate::model::WiringStatus::Ambiguous)
                                        || (matches!(status, crate::model::WiringStatus::Missing)
                                            && model.scanned
                                            && !model.scan_partial)
                                    {
                                        count += 1;
                                    }
                                }
                            }
                            count
                        })
                        .unwrap_or(0);
                    if issues > 0 {
                        let count = Self::format_badge_count(issues);
                        let tooltip = Self::sanitize_badge_tooltip(&format!(
                            "{issues} bean wiring issue(s)"
                        ));
                        let _ = host::set_web_tab_badge(
                            "spring-tab",
                            key,
                            TabBadge::Warning,
                            Some(&count),
                            Some(&tooltip),
                        );
                    } else {
                        let _ = host::set_web_tab_badge(
                            "spring-tab",
                            key,
                            TabBadge::None,
                            None,
                            None,
                        );
                    }
                }
                _ => {}
            }
        }
    }

    fn update_status_bar(&self, root: Option<&str>) {
        let zh = is_zh();
        let active = self.active_profile_for_root(root);
        let badge = active
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(4).collect::<String>());
        let _ = host::set_view_badge("spring", badge.as_deref());
        self.sync_web_tab_badges(root);
        let label = active.as_deref().unwrap_or("default");
        let item = StatusItem {
            text: String::new(),
            tooltip: Some(if zh {
                format!("Spring 当前配置 Profile：{label}（点击切换或打开面板）")
            } else {
                format!("Spring Active Profile: {label} (Click for Spring menu)")
            }),
            command: Some("switch-profile".into()),
        };

        let mut entries = vec![
            StatusMenuEntry::action(
                if zh {
                    "打开 Spring 工具面板"
                } else {
                    "Open Spring Panel"
                },
                "open",
            ),
            StatusMenuEntry::action(
                if zh {
                    "切换激活 Profile..."
                } else {
                    "Switch Active Profile..."
                },
                "switch-profile",
            )
            .with_description(label),
            StatusMenuEntry::action(
                if zh {
                    "对比两个 Profile (Diff)..."
                } else {
                    "Compare Profiles (Diff)..."
                },
                "compare-profiles",
            ),
            StatusMenuEntry::Separator,
        ];

        if let Some(r) = root
            && let Some(model) = self.cache.projects.get(r)
        {
            let profiles = model.all_profiles();
            if !profiles.is_empty() {
                entries.push(StatusMenuEntry::Header(
                    if zh {
                        "快速切换 Profile"
                    } else {
                        "Quick Profiles"
                    }
                    .into(),
                ));
                entries
                    .push(StatusMenuEntry::action("default", "switch-profile").with_argument(""));
                for p in profiles.into_iter().take(12) {
                    entries.push(StatusMenuEntry::action(&p, "switch-profile").with_argument(&p));
                }
                entries.push(StatusMenuEntry::Separator);
            }
        }

        entries.push(StatusMenuEntry::Header(
            if zh {
                "运行时与工具"
            } else {
                "Runtime & Tools"
            }
            .into(),
        ));
        entries.push(StatusMenuEntry::action(
            if zh {
                "同步数据源到 Database"
            } else {
                "Sync Datasource to Database"
            },
            "sync-datasource",
        ));
        entries.push(StatusMenuEntry::action(
            if zh {
                "刷新运行时实例 (Agent / Actuator)"
            } else {
                "Refresh Runtime Instances"
            },
            "refresh-runtime",
        ));
        entries.push(StatusMenuEntry::action(
            if self.is_console_highlighting_enabled() {
                if zh {
                    "关闭启动控制台高亮"
                } else {
                    "Disable Console Highlighting"
                }
            } else if zh {
                "开启启动控制台高亮"
            } else {
                "Enable Console Highlighting"
            },
            "toggle-console-highlight",
        ));

        let _ = host::set_status_item_menu(STATUS_BAR_ID, &item, &entries);
    }

    fn feature_gates(&self) -> HostFeatureGates {
        let overlap_mode = host::setting_string("builtinOverlapMode").unwrap_or_else(|| "auto".into());
        let show_beans = host::setting_bool("showJavaBeanGutterMarkers").unwrap_or(false);
        HostFeatureGates::resolve(self.host_api, &overlap_mode, show_beans)
    }

    fn pick_near_caret(
        &self,
        ctx: &Invocation<'_>,
        title: &str,
        items: &[PickItem],
    ) -> Result<Option<String>, Error> {
        if let Some(ed) = ctx.editor()
            && let Some(line) = ed
                .selections()
                .ok()
                .and_then(|s| s.into_iter().next())
                .map(|r| r.start.line)
        {
            return match host::pick_at(title, &ed.path(), line, items) {
                Ok(picked) => Ok(picked),
                Err(_) => host::pick(title, items),
            };
        }
        host::pick(title, items)
    }

    fn ingest_run_output_chunk(&mut self, raw: &str) -> bool {
        let text = serde_json::from_str::<Value>(raw)
            .ok()
            .and_then(|v| {
                v.get("text")
                    .or_else(|| v.get("chunk"))
                    .or_else(|| v.get("line"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| raw.to_owned());

        let mut changed = false;
        for line in text.lines() {
            // Detect Tomcat / Netty / Undertow started port & optional context path
            let lower = line.to_ascii_lowercase();
            if (lower.contains("tomcat started on port")
                || lower.contains("netty started on port")
                || lower.contains("undertow started on port"))
                && let Some(port) = extract_port_from_boot_log(line)
            {
                let ctx_path = extract_context_path_from_boot_log(line);
                let url = format!("http://localhost:{port}{ctx_path}/actuator");
                if self.discovered_run_urls.len() < 16 && !self.discovered_run_urls.contains(&url) {
                    self.discovered_run_urls.push(url);
                    changed = true;
                }
            }
            if let Some(idx) = lower.find("profile is active:")
                .or_else(|| lower.find("profiles are active:"))
            {
                let after = &line[idx..];
                if let Some((_, rest)) = after.split_once(':') {
                    for part in rest.split(',') {
                        let clean = part.trim().trim_matches('"').trim_matches('\'').trim();
                        if !clean.is_empty()
                            && self.discovered_run_profiles.len() < 16
                            && !self.discovered_run_profiles.iter().any(|p| p == clean)
                        {
                            self.discovered_run_profiles.push(clean.to_owned());
                            changed = true;
                        }
                    }
                }
            }
        }
        changed
    }

    fn all_actuator_urls(&self) -> Vec<String> {
        let mut urls = parse_actuator_urls(host::setting_string("actuatorUrls").as_deref());
        for url in self.custom_actuator_urls.iter().chain(&self.discovered_run_urls) {
            let trimmed = url.trim().trim_end_matches('/').to_owned();
            if !trimmed.is_empty() && !urls.contains(&trimmed) {
                urls.push(trimmed);
            }
        }
        urls
    }

    fn probe_runtime(&mut self, root: Option<&str>) {
        let range = parse_port_range(host::setting_string("agentPortRange").as_deref());
        let urls = self.all_actuator_urls();
        self.runtime_instances = probe_runtime_instances(root, range, &urls);
        self.sync_web_tab_badges(root);
    }

    fn set_profile(&mut self, root: Option<String>, profile: Option<String>) -> Value {
        if let Some(r) = root.clone() {
            match profile.as_deref().map(str::trim) {
                None | Some("") | Some("default") => {
                    self.active_profiles.remove(&r);
                }
                Some(p) => {
                    self.active_profiles.insert(r.clone(), p.to_owned());
                }
            }
            self.persist_profiles();
            let eff_prof = self.active_profile_for_root(Some(&r));
            if let Some(model) = self.cache.projects.get_mut(&r) {
                model.graph_dirty = true;
                model.ensure_bean_graph(eff_prof.as_deref());
            }
            self.update_status_bar(Some(&r));
            if let Some(project) = host::projects().ok().and_then(|l| l.into_iter().find(|p| p.root().ok().as_deref() == Some(r.as_str()))) {
                if let Ok(editors) = host::open_editors()
                    && let Some(ed) = editors.into_iter().find(|e| e.active)
                    && let Ok(text) = project.read_file(&ed.path)
                {
                    self.sync_profile_decorations(&ed.path, &ed.language, &text);
                }
                let _ = project.refresh_line_markers(None);
            }
        }
        host::refresh_view("spring-services");
        let snapshot = self.build_snapshot_json(root.as_deref());
        let msg = json!({
            "op": "snapshot",
            "snapshot": &snapshot,
        });
        let _ = host::post_view_message("spring", &msg.to_string());
        snapshot
    }

    fn sync_profile_decorations(&mut self, path: &str, language: &str, text: &str) {
        if !matches!(language, "java" | "kotlin") {
            return;
        }
        let prof = self.doc_profile_without_scan(path);
        let Some(model) = self.cache.model_for_doc(path, language, text, prof.as_deref()) else {
            let _ = host::set_font_decorations(path, "spring-inactive-profile", &[]);
            return;
        };
        let Some(facts) = model.files.get(path) else {
            let _ = host::set_font_decorations(path, "spring-inactive-profile", &[]);
            return;
        };
        let zh = is_zh();
        let active_label = prof.as_deref().unwrap_or("default");
        let muted_fg = match host::appearance() {
            Appearance::Light => "#6b7280",
            Appearance::Dark => "#9ca3af",
        };
        let mut items = Vec::new();
        for b in &facts.beans {
            if !b.profiles.is_empty() && !bean_matches_profile(b, prof.as_deref()) {
                let target_prof = b
                    .profiles
                    .iter()
                    .find(|p| !p.starts_with('!'))
                    .map(|s| s.as_str())
                    .unwrap_or("");
                let action_label = if target_prof.is_empty() {
                    if zh { "切换 Profile" } else { "Switch Profile" }.to_owned()
                } else if zh {
                    format!("激活 Profile: {target_prof}")
                } else {
                    format!("Activate `{target_prof}`")
                };
                items.push(FontDecoration {
                    range: b.name_range,
                    style: "muted".to_owned(),
                    hover: Some(format!(
                        "@Profile({}) inactive for active profile `{active_label}`",
                        b.profiles.join(", ")
                    )),
                    after: Some(format!(" // inactive ({active_label})")),
                    markdown_hover: Some(format!(
                        "**@Profile({})**\n\nInactive for active profile `{active_label}`.",
                        b.profiles.join(", ")
                    )),
                    colors: Some(DecorationColors {
                        foreground: Some(muted_fg.to_owned()),
                        background: None,
                    }),
                    actions: vec![CardAction {
                        icon: None,
                        label: action_label,
                        tooltip: Some("Switch active Spring profile".to_owned()),
                        command: "switch-profile".to_owned(),
                        argument: if target_prof.is_empty() {
                            None
                        } else {
                            Some(target_prof.to_owned())
                        },
                    }],
                    font: Some(DecorationFont {
                        style: Some(DecorationFontStyle::Italic),
                        ..DecorationFont::default()
                    }),
                });
            }
        }
        let _ = host::set_font_decorations(path, "spring-inactive-profile", &items);
    }

    fn cmd_generate_jpa_entity(
        &mut self,
        ctx: &Invocation<'_>,
        arg: Option<&str>,
    ) -> Result<Option<String>, Error> {
        let zh = is_zh();
        let raw = arg
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Invalid("Missing database table context argument".into()))?;
        let table_ref: DatabaseTableRef = serde_json::from_str(raw)
            .map_err(|e| Error::Invalid(format!("Invalid database table reference: {e}")))?;
        let project = self
            .resolve_project(Some(ctx))
            .ok_or_else(|| Error::NotFound("No open Spring project".into()))?;
        let root = self.ensure_project_scanned(&project, false, false);
        let schema = match project.database_table_schema(&table_ref) {
            Ok(s) => s,
            Err(err) => {
                if matches!(err, Error::Denied(_)) {
                    let _ = host::notify_with_actions(
                        NotificationLevel::Warning,
                        "Spring Data JPA",
                        &err.to_string(),
                        &[NotificationAction::new(
                            if zh { "权限设置..." } else { "Permissions…" },
                            "open-permissions",
                        )],
                    );
                }
                return Err(err);
            }
        };
        let default_pkg = infer_jpa_base_package(self.cache.projects.get(&root));

        let (entity_name, entity_java, repo_name, repo_java) =
            generate_jpa_entity_and_repo(&default_pkg, &table_ref.table, &schema);
        let base_pkg_dir = default_pkg.replace('.', "/");
        let entity_path = format!("src/main/java/{base_pkg_dir}/entity/{entity_name}.java");
        let repo_path = format!("src/main/java/{base_pkg_dir}/repository/{repo_name}.java");
        let preview_content = format!("// {entity_path}\n{entity_java}\n\n// {repo_path}\n{repo_java}");
        let open_preview = || {
            let _ = host::open_content_tab(&ContentTab {
                key: format!("jpa-{}", table_ref.table),
                title: format!("{entity_name}.java"),
                file_name: Some(format!("{entity_name}.java")),
                language: Some("java".to_owned()),
                content: preview_content.clone(),
                read_only: true,
                actions: Vec::new(),
            });
        };

        // Check both destinations (relative and root-qualified) before mutating either file
        // so existing user code is never overwritten.
        let abs_root = root.trim_end_matches('/');
        let path_exists = |rel: &str| -> Result<bool, Error> {
            if project.exists(rel)? {
                return Ok(true);
            }
            if !abs_root.is_empty() {
                return project.exists(&format!("{abs_root}/{rel}"));
            }
            Ok(false)
        };
        let mut existing = Vec::new();
        if path_exists(&entity_path)? {
            existing.push(entity_path.as_str());
        }
        if path_exists(&repo_path)? {
            existing.push(repo_path.as_str());
        }
        if !existing.is_empty() {
            open_preview();
            let joined = existing.join(", ");
            let msg = if zh {
                format!("目标文件已存在，已拒绝覆盖（已在只读预览标签页打开生成代码）：{joined}")
            } else {
                format!(
                    "Refused to overwrite existing file(s): {joined}. Opened generated code in a read-only preview tab instead."
                )
            };
            host::notify(NotificationLevel::Warning, "Spring Data JPA", &msg);
            return Err(Error::Failed(msg));
        }

        match project.write_file(&entity_path, &entity_java) {
            Ok(()) => {
                if let Err(err) = project.write_file(&repo_path, &repo_java) {
                    open_preview();
                    let msg = if zh {
                        format!(
                            "已创建 `{entity_path}`，但写入 `{repo_path}` 失败：{err}（已在只读预览标签页打开完整生成代码）"
                        )
                    } else {
                        format!(
                            "Created `{entity_path}`, but writing `{repo_path}` failed: {err}. Opened generated code in a read-only preview tab."
                        )
                    };
                    host::notify(NotificationLevel::Error, "Spring Data JPA", &msg);
                    return Err(err);
                }
                let _ = host::open_location(&format!("{root}/{entity_path}"), 0, 0);
                host::notify(
                    NotificationLevel::Info,
                    "Spring Data JPA",
                    &if zh {
                        format!("已根据表 `{}` 生成 `{entity_name}` 与 `{repo_name}`。", table_ref.table)
                    } else {
                        format!("Generated `{entity_name}` and `{repo_name}` from table `{}`.", table_ref.table)
                    },
                );
                Ok(Some(entity_path))
            }
            Err(Error::Denied(_)) => {
                open_preview();
                let _ = host::notify_with_actions(
                    NotificationLevel::Warning,
                    "Spring Data JPA",
                    &if zh {
                        "需要 project.write 权限才能直接写入项目文件，已在预览标签页打开生成代码。".to_owned()
                    } else {
                        "Grant `project.write` to write files directly into the project; opened preview tab instead.".to_owned()
                    },
                    &[NotificationAction::new(
                        if zh { "权限设置..." } else { "Permissions…" },
                        "open-permissions",
                    )],
                );
                Ok(Some(entity_name))
            }
            Err(e) => Err(e),
        }
    }

    fn push_snapshot_to_webview(&mut self, root: Option<&str>) {
        let snapshot = self.build_snapshot_json(root);
        let msg = json!({
            "op": "snapshot",
            "snapshot": snapshot,
        });
        let raw = msg.to_string();
        let _ = host::post_view_message("spring", &raw);
        for key in &self.open_web_tabs {
            let _ = host::post_tab_message("spring-tab", key, &raw);
        }
    }

    fn open_editor_tab(&mut self, tab: &str, extra: Value, ctx: Option<&Invocation<'_>>) {
        let _ = self.ensure_active_scanned(ctx, false, false);
        let norm_tab = match tab.trim() {
            "endpoints" | "config" | "data" | "runtime" | "beans" => tab.trim(),
            _ => "beans",
        };
        let key = format!("spring:{norm_tab}");
        let tab_label = match norm_tab {
            "endpoints" => "Spring Endpoints",
            "config" => "Spring Config",
            "data" => "Spring Data & SpEL",
            "runtime" => "Spring Runtime",
            _ => "Spring Beans Graph",
        };
        self.open_web_tabs.insert(key.clone());
        let mut wt = WebTab::new("spring-tab", &key, tab_label);
        wt.placement = TabPlacement::BesideRight;
        wt.params = Some(json!({ "tab": norm_tab, "extra": extra }).to_string());
        if norm_tab == "runtime" && !self.runtime_instances.is_empty() {
            wt.badge = Some(TabBadge::Success);
            wt.badge_tooltip = Some(Self::sanitize_badge_tooltip(&format!(
                "{} live instance(s)",
                self.runtime_instances.len()
            )));
        }
        let _ = host::open_web_tab(&wt);
        let cur = self.current_root();
        self.sync_web_tab_badges(cur.as_deref());
        let snapshot = self.build_snapshot_json(cur.as_deref());
        let _ = host::post_tab_message(
            "spring-tab",
            &key,
            &json!({
                "op": "open-tab",
                "tab": norm_tab,
                "extra": extra,
                "snapshot": snapshot,
            })
            .to_string(),
        );
    }

    fn open_webview_tab(&mut self, tab: &str, extra: Value, ctx: Option<&Invocation<'_>>) {
        let _ = self.ensure_active_scanned(ctx, false, false);
        let payload = json!({
            "tab": tab,
            "extra": extra,
        });
        self.pending_panel_action = Some(payload.clone());
        self.webview_ready = true;
        let _ = host::reveal_view("spring");
        let cur = self.current_root();
        let snapshot = self.build_snapshot_json(cur.as_deref());
        let _ = host::post_view_message(
            "spring",
            &json!({
                "op": "open-tab",
                "tab": tab,
                "extra": extra,
                "snapshot": snapshot,
            })
            .to_string(),
        );
    }

    fn build_snapshot_json(&mut self, root: Option<&str>) -> Value {
        let locale = effective_locale();
        let zh = is_zh_locale(&locale);
        let target_root = root
            .map(str::to_owned)
            .or_else(|| self.current_root())
            .unwrap_or_default();
        let active_profile = if target_root.is_empty() {
            self.active_profile_for_root(None)
        } else {
            self.active_profile_for_root(Some(&target_root))
        };

        let gates = self.feature_gates();
        let host_api_str = self
            .host_api
            .map(|v| format!("{}.{}", v.major, v.minor));

        if let Some(model) = self.cache.projects.get_mut(&target_root) {
            model.ensure_bean_graph(active_profile.as_deref());
        }

        let Some(model) = self.cache.projects.get(&target_root) else {
            return json!({
                "projectRoot": target_root,
                "activeProfile": active_profile,
                "discoveredProfiles": ["default"],
                "locale": locale,
                "consoleHighlighting": self.is_console_highlighting_enabled(),
                "hostApiVersion": host_api_str,
                "featureGates": gates,
                "lastHotSwap": self.last_hotswap,
                "discoveredRunProfiles": self.discovered_run_profiles,
                "starters": { "badges": [] },
                "beans": [],
                "beanEdges": [],
                "cycles": [],
                "endpoints": [],
                "configFiles": [],
                "effectiveProperties": [],
                "configPropClasses": [],
                "entities": [],
                "repositories": [],
                "scheduledSites": [],
                "spelSites": [],
                "runtimeInstances": self.runtime_instances,
            });
        };

        let mut discovered_profiles = vec!["default".to_owned()];
        for p in model.all_profiles() {
            if !discovered_profiles.contains(&p) {
                discovered_profiles.push(p);
            }
        }
        if let Some(ap) = &active_profile
            && !discovered_profiles.contains(ap)
        {
            discovered_profiles.push(ap.clone());
        }

        // Map owner -> outgoing injections for quick bean detail cards
        let bean_idx = BeanLookupIndex::build(model, active_profile.as_deref());
        let mut inj_by_owner: HashMap<&str, Vec<&crate::model::InjectionSite>> = HashMap::new();
        for inj in model.files.values().flat_map(|f| f.injections.iter()) {
            inj_by_owner
                .entry(inj.owner_bean.as_str())
                .or_default()
                .push(inj);
            if inj.owner_class != inj.owner_bean {
                inj_by_owner
                    .entry(inj.owner_class.as_str())
                    .or_default()
                    .push(inj);
            }
        }
        let beans_json: Vec<Value> = model
            .all_beans()
            .into_iter()
            .map(|b| {
                let mut seen_injs = Vec::new();
                let mut deps = Vec::new();
                for owner_key in [b.name.as_str(), b.class_name.as_str()] {
                    if let Some(list) = inj_by_owner.get(owner_key) {
                        for &inj in list {
                            if seen_injs.iter().any(|p| std::ptr::eq(*p, inj)) {
                                continue;
                            }
                            seen_injs.push(inj);
                            let (status, targets) = bean_idx.resolve(inj);
                            deps.push(json!({
                                "field": inj.field_or_param_name,
                                "targetType": inj.target_type,
                                "kind": inj.kind,
                                "status": status,
                                "qualifier": inj.qualifier.as_ref().map(|(q, _)| q),
                                "resolvedIds": targets.into_iter().map(|t| t.bean_id).collect::<Vec<_>>(),
                            }));
                        }
                    }
                }
                json!({
                    "id": b.id,
                    "name": b.name,
                    "className": b.class_name,
                    "classFqn": b.class_fqn,
                    "package": b.package,
                    "stereotype": b.stereotype,
                    "stereotypeLabel": b.stereotype.label(),
                    "scope": b.scope,
                    "isPrimary": b.is_primary,
                    "isLazy": b.is_lazy,
                    "profiles": b.profiles,
                    "qualifiers": b.qualifiers.iter().map(|(q, _)| q).collect::<Vec<_>>(),
                    "file": b.file,
                    "line": b.line,
                    "dependencies": deps,
                })
            })
            .collect();

        let runtime_paths = extract_runtime_mapping_paths(&self.runtime_instances);
        let endpoints =
            unified_endpoints_for_panel(model, active_profile.as_deref(), &runtime_paths);

        let config_files_json: Vec<Value> = model
            .all_config_files()
            .into_iter()
            .map(|cf| {
                json!({
                    "path": cf.path,
                    "profile": cf.profile,
                    "format": format!("{:?}", cf.format).to_ascii_lowercase(),
                    "entryCount": cf.entries.len(),
                })
            })
            .collect();

        let eff_props = model.effective_properties(active_profile.as_deref());
        // Never transmit raw secret property values over the UI bridge; send only `maskedValue`.
        let eff_json: Vec<Value> = eff_props
            .iter()
            .map(|p| {
                json!({
                    "key": p.key,
                    "relaxedKey": p.relaxed_key,
                    "maskedValue": p.masked_value,
                    "sourceFile": p.source_file,
                    "sourceProfile": p.source_profile,
                    "line": p.line,
                    "overriddenFrom": p.overridden_from,
                })
            })
            .collect();

        let cp_classes_json: Vec<Value> = model
            .all_config_prop_classes()
            .into_iter()
            .map(|c| {
                json!({
                    "prefix": c.prefix,
                    "className": c.class_name,
                    "file": c.file,
                    "line": c.range.start.line,
                    "fields": c.fields.iter().map(|f| json!({
                        "name": f.name,
                        "fullKey": f.full_key,
                        "typeName": f.type_name,
                        "defaultValue": f.default_value,
                        "line": f.range.start.line,
                    })).collect::<Vec<_>>(),
                })
            })
            .collect();

        let entities = model.all_entities();
        let entities_by_name: HashMap<&str, &EntityDef> =
            entities.iter().map(|e| (e.name.as_str(), *e)).collect();
        let entities_json: Vec<Value> = entities
            .iter()
            .map(|e| {
                json!({
                    "name": e.name,
                    "fqn": e.fqn,
                    "tableName": e.table_name,
                    "file": e.file,
                    "line": e.range.start.line,
                    "fields": e.fields.iter().map(|f| json!({
                        "name": f.name,
                        "typeName": f.type_name,
                        "columnName": f.column_name,
                        "isId": f.is_id,
                    })).collect::<Vec<_>>(),
                })
            })
            .collect();

        let repos_json: Vec<Value> = model
            .all_repositories()
            .into_iter()
            .map(|r| {
                let methods: Vec<Value> = r
                    .methods
                    .iter()
                    .map(|m| {
                        let errors =
                            validate_repository_method_indexed(r, m, &entities_by_name);
                        let derived = if m.query.is_none() {
                            parse_derived_query(&m.name)
                                .map(|ast| ast.to_jpql_preview(&r.entity_type))
                        } else {
                            None
                        };
                        json!({
                            "name": m.name,
                            "returnType": m.return_type,
                            "line": m.line,
                            "query": m.query.as_ref().map(|q| json!({
                                "text": q.query,
                                "native": q.native,
                            })),
                            "jpqlPreview": derived,
                            "valid": errors.is_empty(),
                            "errors": errors,
                        })
                    })
                    .collect();
                json!({
                    "name": r.name,
                    "baseInterface": r.base_interface,
                    "entityType": r.entity_type,
                    "idType": r.id_type,
                    "file": r.file,
                    "line": r.line,
                    "methods": methods,
                })
            })
            .collect();

        let mut scheduled_json = Vec::new();
        let mut spel_json = Vec::new();
        for f in model.files.values() {
            for s in &f.scheduled_sites {
                let cron_exp = s.cron.as_deref().map(parse_and_explain_cron);
                let summary = cron_exp.as_ref().map(|c| {
                    if zh {
                        c.summary_zh.clone()
                    } else {
                        c.summary_en.clone()
                    }
                });
                let valid = cron_exp.as_ref().is_none_or(|c| c.valid);
                let error = cron_exp.and_then(|c| c.error);
                scheduled_json.push(json!({
                    "methodName": s.method_name,
                    "cron": s.cron,
                    "fixedRate": s.fixed_rate,
                    "fixedDelay": s.fixed_delay,
                    "zone": s.zone,
                    "summary": summary,
                    "valid": valid,
                    "error": error,
                    "file": s.file,
                    "line": s.line,
                }));
            }
            for sp in &f.spel_sites {
                let v = validate_spel(&sp.expr);
                spel_json.push(json!({
                    "expr": sp.expr,
                    "referencedBeans": sp.bean_refs.iter().map(|(b, _)| b).collect::<Vec<_>>(),
                    "valid": v.valid,
                    "summary": v.summary,
                    "error": v.error,
                    "file": sp.file,
                    "line": sp.line,
                }));
            }
        }

        let mut starters_val = serde_json::to_value(&model.starters).unwrap_or(json!({}));
        if let Some(obj) = starters_val.as_object_mut() {
            obj.insert("badges".into(), json!(model.starters.badges()));
        }

        json!({
            "projectRoot": target_root,
            "activeProfile": active_profile,
            "discoveredProfiles": discovered_profiles,
            "locale": locale,
            "consoleHighlighting": self.is_console_highlighting_enabled(),
            "hostApiVersion": host_api_str,
            "featureGates": gates,
            "lastHotSwap": self.last_hotswap,
            "discoveredRunProfiles": self.discovered_run_profiles,
            "starters": starters_val,
            "beans": beans_json,
            "beanEdges": model.bean_edges,
            "cycles": model.cycles,
            "endpoints": endpoints,
            "configFiles": config_files_json,
            "effectiveProperties": eff_json,
            "configPropClasses": cp_classes_json,
            "entities": entities_json,
            "repositories": repos_json,
            "scheduledSites": scheduled_json,
            "spelSites": spel_json,
            "runtimeInstances": self.runtime_instances,
        })
    }

    fn find_endpoint_for_command(
        &mut self,
        ctx: &Invocation<'_>,
        arg: Option<&str>,
    ) -> Option<(EndpointDef, String, String)> {
        let root = self.ensure_active_scanned(Some(ctx), false, false)?;
        let active_profile = self.active_profile_for_root(Some(&root));
        let model = self.cache.projects.get(&root)?;
        let (base_host, ctx_path) = resolve_base_url(model, active_profile.as_deref());

        if let Some(a) = arg
            && let Some((path, line_str)) = a.rsplit_once(':')
            && let Ok(line) = line_str.parse::<u32>()
            && let Some(facts) = model.files.get(path)
            && let Some(ep) = facts.endpoints.iter().find(|e| e.line == line)
        {
            return Some((ep.clone(), base_host, ctx_path));
        }

        if let Some(ed) = ctx.editor()
            && let Ok(doc) = ed.document()
        {
            self.cache.update_file(
                &root,
                &ed.path(),
                &ed.language(),
                &doc.text,
                active_profile.as_deref(),
            );
            let caret_line = ed
                .selections()
                .ok()
                .and_then(|s| s.into_iter().next())
                .map(|r| r.start.line)
                .unwrap_or(0);
            if let Some(model) = self.cache.projects.get(&root)
                && let Some(facts) = model.files.get(&ed.path())
            {
                let ep = facts
                    .endpoints
                    .iter()
                    .find(|e| {
                        e.line == caret_line
                            || position_contains(e.range, Position::new(caret_line, 0))
                    })
                    .or_else(|| {
                        facts
                            .endpoints
                            .iter()
                            .min_by_key(|e| e.line.abs_diff(caret_line))
                    })?;
                return Some((ep.clone(), base_host, ctx_path));
            }
        }
        None
    }

    fn prefs_inlay() -> InlayPrefs {
        InlayPrefs {
            enabled: host::setting_bool("inlayHintsEnabled").unwrap_or(true),
            value_hints: host::setting_bool("showValueInlayHints").unwrap_or(true),
            bean_hints: host::setting_bool("showBeanInlayHints").unwrap_or(true),
            endpoint_hints: host::setting_bool("showEndpointInlayHints").unwrap_or(true),
            cron_hints: host::setting_bool("showCronInlayHints").unwrap_or(true),
        }
    }

    fn project_root_for_path(&mut self, path: &str) -> String {
        if let Some(cached_root) = self
            .cache
            .projects
            .keys()
            .filter(|r| path_within_root(r, path))
            .max_by_key(|r| r.len())
            .cloned()
        {
            return cached_root;
        }
        if let Some(p) = host::project_of(path)
            && let Ok(root) = p.root()
        {
            self.last_project_root = Some(root.clone());
            return root;
        }
        self.cache.resolve_root_for_doc(path)
    }

    fn doc_profile_without_scan(&mut self, path: &str) -> Option<String> {
        let root = if let Some(cached_root) = self
            .cache
            .projects
            .keys()
            .filter(|r| path_within_root(r, path))
            .max_by_key(|r| r.len())
            .cloned()
        {
            Some(cached_root)
        } else if let Some(p) = host::project_of(path)
            && let Ok(root) = p.root()
        {
            self.cache.get_or_init(&root);
            self.last_project_root = Some(root.clone());
            Some(root)
        } else {
            self.current_root()
        };
        self.active_profile_for_root(root.as_deref())
    }

    fn doc_profile(&mut self, path: &str, language: &str, text: &str) -> Option<String> {
        if let Some(p) = host::project_of(path)
            && let Ok(root) = p.root()
        {
            self.last_project_root = Some(root.clone());
            if self
                .cache
                .projects
                .get(&root)
                .is_none_or(|m| !m.scanned && !m.config_bootstrapped)
            {
                bootstrap_config_files(&mut self.cache, &p);
            }
            return self.active_profile_for_root(Some(&root));
        }
        let prof = self.active_profile_for_root(self.current_root().as_deref());
        let _ = (path, language, text);
        prof
    }

    fn cmd_switch_profile(
        &mut self,
        ctx: &Invocation<'_>,
        arg: Option<&str>,
    ) -> Result<Option<String>, Error> {
        let root = self.ensure_active_scanned(Some(ctx), false, false);
        let zh = is_zh();
        let chosen = if let Some(a) = arg {
            Some(a.trim().to_owned())
        } else {
            let mut items = vec![PickItem::new("", "default (no profile override)")];
            if let Some(r) = &root
                && let Some(model) = self.cache.projects.get(r)
            {
                for p in model.all_profiles() {
                    items.push(PickItem::new(&p, &p).description(if zh {
                        "激活该 Spring Profile"
                    } else {
                        "Activate Spring profile"
                    }));
                }
            }
            items.push(PickItem::new(
                "__custom__",
                if zh {
                    "自定义 Profile 名称..."
                } else {
                    "Enter custom profile name..."
                },
            ));
            match self.pick_near_caret(
                ctx,
                if zh {
                    "切换激活的 Spring Profile"
                } else {
                    "Switch Active Spring Profile"
                },
                &items,
            )? {
                None => return Ok(None),
                Some(k) if k == "__custom__" => host::input(
                    if zh {
                        "输入 Spring Profile（例如 dev,test，留空恢复默认）"
                    } else {
                        "Enter Spring profile (e.g. dev,test; empty for default)"
                    },
                    self.active_profile_for_root(root.as_deref()).as_deref(),
                )?,
                Some(k) => Some(k),
            }
        };

        let Some(prof_str) = chosen else {
            return Ok(None);
        };
        let next = (!prof_str.trim().is_empty()).then(|| prof_str.trim().to_owned());
        self.set_profile(root, next.clone());
        let display = next.as_deref().unwrap_or("default");
        host::notify(
            NotificationLevel::Info,
            "Spring Boot",
            &if zh {
                format!("已切换激活 Profile 为 `{display}`。")
            } else {
                format!("Active Spring profile set to `{display}`.")
            },
        );
        Ok(Some(display.to_owned()))
    }

    fn cmd_compare_profiles(
        &mut self,
        ctx: &Invocation<'_>,
        arg: Option<&str>,
    ) -> Result<Option<String>, Error> {
        let root = self
            .ensure_active_scanned(Some(ctx), false, false)
            .ok_or_else(|| Error::NotFound("No open Spring project".into()))?;
        let zh = is_zh();
        let mut profiles = vec!["default".to_owned()];
        if let Some(model) = self.cache.projects.get(&root) {
            for p in model.all_profiles() {
                if !profiles.contains(&p) {
                    profiles.push(p);
                }
            }
        }

        let (left_p, right_p) = if let Some(pair) = arg
            && let Some((a, b)) = pair.split_once('|')
        {
            (a.trim().to_owned(), b.trim().to_owned())
        } else {
            let items: Vec<PickItem> = profiles.iter().map(|p| PickItem::new(p, p)).collect();
            let Some(l) = self.pick_near_caret(
                ctx,
                if zh {
                    "选择左侧基准 Profile"
                } else {
                    "Select Left (Base) Profile"
                },
                &items,
            )?
            else {
                return Ok(None);
            };
            let Some(r) = self.pick_near_caret(
                ctx,
                if zh {
                    "选择右侧对比 Profile"
                } else {
                    "Select Right (Target) Profile"
                },
                &items,
            )?
            else {
                return Ok(None);
            };
            (l, r)
        };

        let model = self
            .cache
            .projects
            .get(&root)
            .ok_or_else(|| Error::NotFound("Spring model unavailable".into()))?;
        let cf_refs = model.all_config_files();
        let p1 = (left_p != "default" && !left_p.is_empty()).then_some(left_p.as_str());
        let p2 = (right_p != "default" && !right_p.is_empty()).then_some(right_p.as_str());
        let eff1 = resolve_effective_properties(&cf_refs, p1);
        let eff2 = resolve_effective_properties(&cf_refs, p2);
        let diff = ContentDiff {
            left: render_effective_for_diff(&eff1),
            right: render_effective_for_diff(&eff2),
            left_label: Some(format!("Profile: {left_p}")),
            right_label: Some(format!("Profile: {right_p}")),
            title: Some(format!(
                "Spring Effective Config Diff ({left_p} ↔ {right_p})"
            )),
        };
        host::open_diff(&diff, Some("spring-profile-diff.properties"))?;
        Ok(Some(format!("{left_p}|{right_p}")))
    }

    fn cmd_convert_yaml_properties(
        &mut self,
        ctx: &Invocation<'_>,
    ) -> Result<Option<String>, Error> {
        let ed = ctx
            .editor()
            .ok_or_else(|| Error::NotFound("No focused editor".into()))?;
        let doc = ed.document()?;
        let lang = ed.language();
        let lower_path = ed.path().to_ascii_lowercase();
        let is_props = lang == "properties" || lower_path.ends_with(".properties");
        let (converted, target_ext, target_lang) = if is_props {
            match properties_to_yaml(&doc.text) {
                Ok(out) => (out, "yml", "yaml"),
                Err(msg) => {
                    host::notify(NotificationLevel::Warning, "Spring Config", &msg);
                    return Ok(None);
                }
            }
        } else {
            match yaml_to_properties(&doc.text) {
                Ok(out) => (out, "properties", "properties"),
                Err(msg) => {
                    host::notify(NotificationLevel::Warning, "Spring Config", &msg);
                    return Ok(None);
                }
            }
        };

        let ed_path = ed.path();
        let base_name = ed_path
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
        Ok(Some(target_lang.into()))
    }

    fn cmd_convert_field_to_constructor(
        &mut self,
        ctx: &Invocation<'_>,
    ) -> Result<Option<String>, Error> {
        let zh = is_zh();
        let ed = ctx
            .editor()
            .ok_or_else(|| Error::NotFound("No focused editor".into()))?;
        let lang = ed.language();
        let lower_path = ed.path().to_ascii_lowercase();
        if lang != "java" && !lower_path.ends_with(".java") {
            host::notify(
                NotificationLevel::Info,
                "Spring Refactor",
                if zh {
                    "仅支持在 Java 文件中将字段注入转换为构造器注入。"
                } else {
                    "Field-to-constructor conversion only supports Java files."
                },
            );
            return Ok(None);
        }
        let doc = ed.document()?;
        let edits = match ed
            .selections()
            .ok()
            .and_then(|selections| selections.into_iter().next())
        {
            Some(selection) => {
                convert_field_injection_to_constructor_at(&doc.text, selection.start)
            }
            // Legacy hosts without selections retain the original first-class behavior.
            None => convert_field_injection_to_constructor(&doc.text),
        };
        let Some(edits) = edits else {
            host::notify(
                NotificationLevel::Info,
                "Spring Refactor",
                if zh {
                    "当前类包含已有构造函数或暂不支持安全转换的字段，已跳过修改。"
                } else {
                    "No safely convertible field injections found (existing constructors or unsupported field layouts are left unchanged)."
                },
            );
            return Ok(None);
        };
        ed.apply_edits(doc.version, &edits)?;
        host::notify(
            NotificationLevel::Info,
            "Spring Refactor",
            if zh {
                "已将字段注入转换为推荐的构造器注入。"
            } else {
                "Converted field injection to constructor injection."
            },
        );
        Ok(Some("converted".into()))
    }

    fn cmd_navigate_bean_candidates(
        &mut self,
        ctx: &Invocation<'_>,
    ) -> Result<Option<String>, Error> {
        let zh = is_zh();
        let ed = ctx
            .editor()
            .ok_or_else(|| Error::NotFound("No focused editor".into()))?;
        let doc = ed.document()?;
        let root = self
            .ensure_active_scanned(Some(ctx), false, false)
            .unwrap_or_else(|| {
                ed.path()
                    .rsplit_once('/')
                    .map(|(d, _)| d.to_owned())
                    .unwrap_or_else(|| "/".into())
            });
        let prof = self.active_profile_for_root(Some(&root));
        self.cache.update_file(
            &root,
            &ed.path(),
            &ed.language(),
            &doc.text,
            prof.as_deref(),
        );
        let at = ed
            .selections()?
            .into_iter()
            .next()
            .map(|r| r.start)
            .unwrap_or_default();

        let model = self
            .cache
            .projects
            .get(&root)
            .ok_or_else(|| Error::NotFound("Spring model unavailable".into()))?;
        let Some(facts) = model.files.get(&ed.path()) else {
            return Ok(None);
        };

        let mut locs: Vec<(String, String, Location)> = Vec::new();
        for inj in &facts.injections {
            if inj.line == at.line || position_contains(inj.range, at) {
                let (_, targets) = resolve_injection(model, inj, prof.as_deref());
                for t in targets {
                    locs.push((
                        t.bean_name.clone(),
                        format!("{} · {}", t.class_name, t.file),
                        SpringProjectModel::to_location(&t.file, t.range),
                    ));
                }
            }
        }
        if locs.is_empty()
            && facts
                .beans
                .iter()
                .any(|b| b.line == at.line || position_contains(b.name_range, at))
        {
            let bean_idx = BeanLookupIndex::build(model, prof.as_deref());
            for b in &facts.beans {
                if b.line == at.line || position_contains(b.name_range, at) {
                    for inj in model.all_injections() {
                        let (_, targets) = bean_idx.resolve(inj);
                        if targets.iter().any(|t| t.bean_id == b.id) {
                            locs.push((
                                format!("{}.{}", inj.owner_class, inj.field_or_param_name),
                                inj.file.clone(),
                                SpringProjectModel::to_location(&inj.file, inj.range),
                            ));
                        }
                    }
                }
            }
        }
        if locs.is_empty() {
            for ev in &facts.event_sites {
                if ev.line == at.line || position_contains(ev.range, at) {
                    for f in model.files.values() {
                        for other in &f.event_sites {
                            if other.kind != ev.kind && other.event_type == ev.event_type {
                                locs.push((
                                    other
                                        .method_name
                                        .clone()
                                        .unwrap_or_else(|| other.event_type.clone()),
                                    other.file.clone(),
                                    SpringProjectModel::to_location(&other.file, other.range),
                                ));
                            }
                        }
                    }
                }
            }
        }

        if locs.is_empty() {
            host::notify(
                NotificationLevel::Info,
                "Spring Navigation",
                if zh {
                    "光标处未找到关联的 Spring Bean 或注入点。"
                } else {
                    "No Spring Bean candidates or injection sites found at caret."
                },
            );
            return Ok(None);
        }
        if locs.len() == 1 {
            let l = &locs[0].2;
            host::open_location(&l.path, l.range.start.line, l.range.start.character)?;
            return Ok(Some(l.path.clone()));
        }

        let items: Vec<PickItem> = locs
            .iter()
            .enumerate()
            .map(|(i, (title, desc, _))| PickItem::new(&i.to_string(), title).description(desc))
            .collect();
        if let Some(chosen) = self.pick_near_caret(
            ctx,
            if zh {
                "跳转到 Spring Bean / 注入点"
            } else {
                "Navigate to Spring Bean Candidate"
            },
            &items,
        )? && let Ok(idx) = chosen.parse::<usize>()
            && let Some((_, _, loc)) = locs.get(idx)
        {
            host::open_location(&loc.path, loc.range.start.line, loc.range.start.character)?;
            return Ok(Some(loc.path.clone()));
        }
        Ok(None)
    }

    fn cmd_explain_cron(
        &mut self,
        ctx: &Invocation<'_>,
        arg: Option<&str>,
    ) -> Result<Option<String>, Error> {
        let zh = is_zh();
        let mut expr = arg.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        if expr.is_none()
            && let Some(ed) = ctx.editor()
            && let Ok(doc) = ed.document()
        {
            let pos = ed
                .selections()
                .ok()
                .and_then(|s| s.into_iter().next())
                .map(|r| r.start)
                .unwrap_or_default();
            let idx = LineIndex::new(&doc.text);
            if let Some((q, _)) = quoted_string_at(&doc.text, &idx, pos) {
                expr = Some(q);
            } else {
                let root = self
                    .ensure_active_scanned(Some(ctx), false, false)
                    .unwrap_or_default();
                let prof = self.active_profile_for_root(Some(&root));
                self.cache.update_file(
                    &root,
                    &ed.path(),
                    &ed.language(),
                    &doc.text,
                    prof.as_deref(),
                );
                if let Some(facts) = self
                    .cache
                    .projects
                    .get(&root)
                    .and_then(|m| m.files.get(&ed.path()))
                {
                    expr = facts
                        .scheduled_sites
                        .iter()
                        .find(|s| s.line == pos.line || position_contains(s.range, pos))
                        .and_then(|s| s.cron.clone());
                }
            }
        }

        let raw = match expr {
            Some(v) => v,
            None => match host::input(
                if zh {
                    "输入 6 位 Spring Cron 表达式（秒 分 时 日 月 周）"
                } else {
                    "Enter 6-field Spring Cron expression (sec min hour dom month dow)"
                },
                Some("0 */15 * * * *"),
            )? {
                Some(val) => val,
                None => return Ok(None),
            },
        };

        let exp = parse_and_explain_cron(&raw);
        let summary = if let Some(err) = &exp.error {
            format!("Invalid cron `{raw}`: {err}")
        } else if zh {
            format!("`{raw}` → {}", exp.summary_zh)
        } else {
            format!("`{raw}` → {}", exp.summary_en)
        };
        host::notify(
            if exp.valid {
                NotificationLevel::Info
            } else {
                NotificationLevel::Warning
            },
            "Spring Cron",
            &summary,
        );
        self.open_webview_tab("data", json!({ "cron": raw }), Some(ctx));
        Ok(Some(summary))
    }

    fn cmd_connect_actuator(
        &mut self,
        ctx: &Invocation<'_>,
        arg: Option<&str>,
    ) -> Result<Option<String>, Error> {
        let zh = is_zh();
        let url = match arg {
            Some(u) if !u.trim().is_empty() => u.trim().to_owned(),
            _ => match host::input(
                if zh {
                    "输入 Spring Boot Actuator 地址（例如 http://localhost:8080/actuator）"
                } else {
                    "Spring Boot Actuator base URL (e.g. http://localhost:8080/actuator)"
                },
                Some("http://localhost:8080/actuator"),
            )? {
                Some(v) => v.trim().to_owned(),
                None => return Ok(None),
            },
        };
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(Error::Invalid(
                "Actuator URL must start with http:// or https://".into(),
            ));
        }
        let clean = url.trim_end_matches('/').to_owned();
        if !self.custom_actuator_urls.contains(&clean) {
            self.custom_actuator_urls.push(clean.clone());
            self.persist_custom_urls();
        }
        let root = self.ensure_active_scanned(Some(ctx), false, false);
        self.probe_runtime(root.as_deref());
        host::refresh_view("spring-services");
        self.push_snapshot_to_webview(root.as_deref());
        host::notify(
            NotificationLevel::Info,
            "Spring Actuator",
            &if zh {
                format!(
                    "已添加并探测 `{clean}`，当前在线实例数：{}。",
                    self.runtime_instances.len()
                )
            } else {
                format!(
                    "Probed `{clean}` ({} live instance(s)).",
                    self.runtime_instances.len()
                )
            },
        );
        Ok(Some(clean))
    }

    fn handle_webview_rpc(
        &mut self,
        id: Value,
        method: &str,
        params: &Value,
        ctx: &Invocation<'_>,
    ) {
        self.handle_webview_rpc_to(id, method, params, ctx, None);
    }

    fn handle_webview_rpc_to(
        &mut self,
        id: Value,
        method: &str,
        params: &Value,
        ctx: &Invocation<'_>,
        tab_key: Option<&str>,
    ) {
        let result = self.eval_webview_rpc(method, params, ctx);
        let reply = match result {
            Ok(data) => json!({ "op": "rpc-result", "id": id, "ok": true, "data": data }),
            Err(err) => json!({ "op": "rpc-result", "id": id, "ok": false, "error": err }),
        };
        if let Some(key) = tab_key {
            let _ = host::post_tab_message("spring-tab", key, &reply.to_string());
        } else {
            let _ = host::post_view_message("spring", &reply.to_string());
        }
    }

    fn eval_webview_rpc(
        &mut self,
        method: &str,
        params: &Value,
        ctx: &Invocation<'_>,
    ) -> Result<Value, String> {
        match method {
            "project.snapshot" => {
                let root = self.ensure_active_scanned(Some(ctx), false, false);
                Ok(self.build_snapshot_json(root.as_deref()))
            }
            "project.refresh" => {
                let root = self.ensure_active_scanned(Some(ctx), true, true);
                self.update_status_bar(root.as_deref());
                host::refresh_view("spring-services");
                Ok(self.build_snapshot_json(root.as_deref()))
            }
            "profile.set" => {
                let root = self.ensure_active_scanned(Some(ctx), false, false);
                let prof = params
                    .get("profile")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                Ok(self.set_profile(root, prof))
            }
            "profile.diff" => {
                let l = params
                    .get("leftProfile")
                    .and_then(Value::as_str)
                    .unwrap_or("default");
                let r = params
                    .get("rightProfile")
                    .and_then(Value::as_str)
                    .unwrap_or("default");
                self.cmd_compare_profiles(ctx, Some(&format!("{l}|{r}")))
                    .map(|_| json!({ "ok": true }))
                    .map_err(|e| e.to_string())
            }
            "config.convert" => {
                let fmt = params
                    .get("format")
                    .and_then(Value::as_str)
                    .unwrap_or("yaml");
                let text = params.get("text").and_then(Value::as_str).unwrap_or("");
                let converted = if fmt == "yaml" {
                    yaml_to_properties(text)?
                } else {
                    properties_to_yaml(text)?
                };
                Ok(json!({ "converted": converted }))
            }
            "editor.open" => {
                let path = params
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing path".to_owned())?;
                let line = params.get("line").and_then(Value::as_u64).unwrap_or(0) as u32;
                let col = params.get("character").and_then(Value::as_u64).unwrap_or(0) as u32;
                host::open_location(path, line, col).map_err(|e| e.to_string())?;
                Ok(json!({ "ok": true }))
            }
            "clipboard.copy" => {
                let text = params.get("text").and_then(Value::as_str).unwrap_or("");
                host::copy_to_clipboard(text).map_err(|e| e.to_string())?;
                Ok(json!({ "ok": true }))
            }
            "endpoint.curl" => {
                let ep_id = params.get("id").and_then(Value::as_str).unwrap_or("");
                let root = self.ensure_active_scanned(Some(ctx), false, false);
                let prof = self.active_profile_for_root(root.as_deref());
                let model = root
                    .as_deref()
                    .and_then(|r| self.cache.projects.get(r))
                    .ok_or_else(|| "no indexed Spring project".to_owned())?;
                let (base_host, ctx_path) = resolve_base_url(model, prof.as_deref());
                let items = unified_endpoints_for_panel(model, prof.as_deref(), &[]);
                let item = items
                    .iter()
                    .find(|x| x.id == ep_id)
                    .ok_or_else(|| "endpoint not found".to_owned())?;
                let ep = model
                    .all_endpoints()
                    .into_iter()
                    .find(|e| e.file == item.file && e.line == item.line)
                    .ok_or_else(|| "endpoint source missing".to_owned())?;
                let curl = format_curl(ep, &base_host, &ctx_path);
                let _ = host::copy_to_clipboard(&curl);
                Ok(json!({ "curl": curl }))
            }
            "spel.validate" => {
                let expr = params
                    .get("expression")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let v = validate_spel(expr);
                Ok(json!({
                    "valid": v.valid,
                    "summary": v.summary,
                    "error": v.error,
                    "beanRefs": v.bean_refs.into_iter().map(|(b, _)| b).collect::<Vec<_>>(),
                    "propRefs": v.prop_refs.into_iter().map(|(p, _)| p).collect::<Vec<_>>(),
                }))
            }
            "cron.explain" => {
                let expr = params
                    .get("expression")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let e = parse_and_explain_cron(expr);
                Ok(json!({
                    "valid": e.valid,
                    "summaryEn": e.summary_en,
                    "summaryZh": e.summary_zh,
                    "fields": e.fields,
                    "error": e.error,
                }))
            }
            "runtime.refresh" => {
                let root = self.ensure_active_scanned(Some(ctx), false, false);
                self.probe_runtime(root.as_deref());
                host::refresh_view("spring-services");
                Ok(json!({ "instances": self.runtime_instances }))
            }
            "runtime.connect" => {
                let url = params.get("url").and_then(Value::as_str).unwrap_or("");
                self.cmd_connect_actuator(ctx, Some(url))
                    .map_err(|e| e.to_string())?;
                Ok(json!({ "instances": self.runtime_instances }))
            }
            "runtime.setLogger" => {
                let inst_id = params
                    .get("instanceId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let logger = params
                    .get("logger")
                    .and_then(Value::as_str)
                    .unwrap_or("ROOT");
                let level = params.get("level").and_then(Value::as_str);
                let inst = self
                    .runtime_instances
                    .iter()
                    .find(|i| i.id == inst_id)
                    .ok_or_else(|| "runtime instance not found".to_owned())?
                    .clone();
                set_runtime_logger_level(&inst, logger, level)?;
                let root = self.current_root();
                self.probe_runtime(root.as_deref());
                host::refresh_view("spring-services");
                Ok(json!({ "instances": self.runtime_instances }))
            }
            "runtime.openBrowser" => {
                let inst_id = params
                    .get("instanceId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let url = self
                    .runtime_instances
                    .iter()
                    .find(|i| i.id == inst_id)
                    .map(|inst| {
                        if let Some(p) = inst.server_port {
                            format!("http://localhost:{p}{}", inst.context_path)
                        } else {
                            inst.base_url.clone()
                        }
                    })
                    .ok_or_else(|| "runtime instance not found".to_owned())?;
                host::open_url(&url).map_err(|e| e.to_string())?;
                Ok(json!({ "url": url }))
            }
            "datasource.sync" => {
                let project = self
                    .resolve_project(Some(ctx))
                    .ok_or_else(|| "no open project".to_owned())?;
                let root = self.ensure_project_scanned(&project, false, false);
                let prof = self.active_profile_for_root(Some(&root));
                let model = self
                    .cache
                    .projects
                    .get(&root)
                    .ok_or_else(|| "Spring model unavailable".to_owned())?;
                let name = sync_datasource_to_openidea(&project, model, prof.as_deref())?;
                Ok(json!({ "name": name }))
            }
            "console.toggle" => {
                let next = !self.is_console_highlighting_enabled();
                self.console_highlight_override = Some(next);
                self.persist_console_override();
                self.sync_console_rules();
                self.update_status_bar(self.current_root().as_deref());
                Ok(json!({ "enabled": next }))
            }
            "view.openInTab" => {
                let tab = params.get("tab").and_then(Value::as_str).unwrap_or("beans");
                let extra = params.get("extra").cloned().unwrap_or_else(|| json!({}));
                self.open_editor_tab(tab, extra, Some(ctx));
                Ok(json!({ "ok": true, "tab": tab }))
            }
            other => Err(format!("Unknown RPC method: {other}")),
        }
    }
}

impl Plugin for SpringPlugin {
    fn activate(&mut self, ctx: &Context) -> Result<(), Error> {
        self.host_api = HostApiVersion::parse(&ctx.api_version);
        if ctx.has("storage") {
            self.restore_storage();
        }
        if ctx.has("events") {
            let _ = host::subscribe(EventKind::FileSaved);
            let _ = host::subscribe_paths_with_options(
                "files-changed",
                &SubscriptionOptions {
                    globs: vec![
                        "**/*.java".to_owned(),
                        "**/*.kt".to_owned(),
                        "**/*.xml".to_owned(),
                        "**/application*.yml".to_owned(),
                        "**/application*.yaml".to_owned(),
                        "**/application*.properties".to_owned(),
                        "**/pom.xml".to_owned(),
                        "**/build.gradle*".to_owned(),
                    ],
                    debounce_ms: Some(350),
                },
            );
            let _ = host::subscribe(EventKind::SettingsChanged);
            let _ = host::subscribe(EventKind::EditorFocused);
            let _ = host::subscribe(EventKind::CaretMoved);
            let _ = host::subscribe(EventKind::ProjectClosed);
            let _ = host::subscribe(EventKind::BuildSynced);
            let _ = host::subscribe(EventKind::JavaClassesRedefined);
            if ctx.has("run.output") {
                let _ = host::subscribe(EventKind::RunOutput);
            }
        }
        self.sync_console_rules();
        if ctx.has("project.read")
            && let Ok(projects) = host::projects()
            && let Some(first) = projects.into_iter().next()
            && let Ok(root) = first.root()
        {
            self.last_project_root = Some(root);
        }
        let root = self.current_root();
        self.update_status_bar(root.as_deref());
        Ok(())
    }

    fn handle_events(&mut self, events: &[Event], ctx: &Invocation) {
        let mut model_dirty = false;
        let mut settings_dirty = false;

        for ev in events {
            match ev {
                Event::FileSaved(path) => {
                    if !is_ignored_build_path(path)
                        && crate::index::is_spring_metadata_filename(path)
                    {
                        if crate::index::is_spring_metadata_json_filename(path)
                            && let Some(project) = host::project_of(path).or_else(|| ctx.project())
                            && let Ok(root) = project.root()
                            && let Ok(text) = project.read_file(path)
                        {
                            let parsed = crate::boot_metadata::parse_metadata_json(&text);
                            self.cache.upsert_custom_metadata_file(&root, path, parsed);
                            self.last_project_root = Some(root);
                            model_dirty = true;
                        }
                    } else if should_index_path(path)
                        && let Some(project) = host::project_of(path).or_else(|| ctx.project())
                        && let Ok(root) = project.root()
                        && let Ok(text) = project.read_file(path)
                    {
                        let lang = detect_language_from_path(path);
                        self.cache.update_file_lazy(&root, path, lang, &text);
                        self.sync_profile_decorations(path, lang, &text);
                        self.last_project_root = Some(root);
                        model_dirty = true;
                    }
                }
                Event::FilesChanged(batch) => {
                    if let Some(project) = self.resolve_project(Some(ctx))
                        && let Ok(root) = project.root()
                    {
                        if batch.created.len() + batch.modified.len() > 200 {
                            let total_events = batch.created.len()
                                + batch.modified.len()
                                + batch.removed.len();
                            if total_events > 2000 {
                                if let Some(model) = self.cache.projects.get_mut(&root) {
                                    model.files.clear();
                                    model.file_hashes.clear();
                                    model.custom_metadata_files.clear();
                                    model.custom_metadata.clear();
                                    model.scanned = false;
                                    model.config_bootstrapped = false;
                                    model.scan_partial = false;
                                    model.graph_dirty = true;
                                    model.config_rev = model.config_rev.wrapping_add(1);
                                    model.metadata_rev = model.metadata_rev.wrapping_add(1);
                                }
                            } else {
                                for path in batch
                                    .created
                                    .iter()
                                    .chain(&batch.modified)
                                    .chain(&batch.removed)
                                {
                                    if crate::index::is_spring_metadata_filename(path) {
                                        self.cache.remove_custom_metadata_file(&root, path);
                                    } else if should_index_path(path) {
                                        self.cache.invalidate_file_path(&root, path);
                                    }
                                }
                                if let Some(model) = self.cache.projects.get_mut(&root) {
                                    model.scanned = false;
                                    model.scan_partial = false;
                                    model.graph_dirty = true;
                                }
                            }
                            model_dirty = true;
                        } else {
                            for path in batch.created.iter().chain(&batch.modified) {
                                if !is_ignored_build_path(path) {
                                    if crate::index::is_spring_metadata_filename(path) {
                                        if crate::index::is_spring_metadata_json_filename(path)
                                            && let Ok(text) = project.read_file(path)
                                        {
                                            let parsed = crate::boot_metadata::parse_metadata_json(&text);
                                            self.cache.upsert_custom_metadata_file(&root, path, parsed);
                                            model_dirty = true;
                                        }
                                    } else if should_index_path(path)
                                        && let Ok(text) = project.read_file(path)
                                    {
                                        self.cache.update_file_lazy(
                                            &root,
                                            path,
                                            detect_language_from_path(path),
                                            &text,
                                        );
                                        model_dirty = true;
                                    }
                                }
                            }
                            for removed in &batch.removed {
                                if !is_ignored_build_path(removed) {
                                    if crate::index::is_spring_metadata_filename(removed) {
                                        self.cache.remove_custom_metadata_file(&root, removed);
                                        model_dirty = true;
                                    } else if should_index_path(removed) {
                                        self.cache.remove_file_lazy(&root, removed);
                                        model_dirty = true;
                                    }
                                }
                            }
                        }
                    }
                }
                Event::EditorFocused(Some(path)) => {
                    if let Some(p) = host::project_of(path)
                        && let Ok(root) = p.root()
                    {
                        let lower = path.to_ascii_lowercase();
                        if (lower.ends_with(".java")
                            || lower.ends_with(".kt")
                            || lower.ends_with(".kts"))
                            && let Ok(text) = p.read_file(path)
                        {
                            self.sync_profile_decorations(
                                path,
                                detect_language_from_path(path),
                                &text,
                            );
                        }
                        self.last_project_root = Some(root);
                        self.update_status_bar(self.last_project_root.as_deref());
                    }
                }
                Event::Other { kind, data } if kind == "caret-moved" => {
                    if let Ok(v) = serde_json::from_str::<Value>(data)
                        && let Some(path) = v.get("path").and_then(Value::as_str)
                        && should_index_path(path)
                    {
                        let pos_val = v.get("position").unwrap_or(&v);
                        let line = pos_val
                            .get("line")
                            .and_then(Value::as_u64)
                            .unwrap_or(0) as u32;
                        let character = pos_val
                            .get("character")
                            .and_then(Value::as_u64)
                            .unwrap_or(0) as u32;
                        let pos = Position::new(line, character);
                        let root = self.project_root_for_path(path);
                        if let Some(m) = self.cache.projects.get(&root)
                            && let Some(facts) = m.files.get(path)
                            && let Some(bean) = facts
                                .beans
                                .iter()
                                .find(|b| position_contains(b.decl_range, pos) || b.line == pos.line)
                        {
                            let _ = host::post_view_message(
                                "spring",
                                &json!({
                                    "op": "scroll-to-bean",
                                    "beanId": bean.id,
                                    "path": path,
                                    "line": line,
                                })
                                .to_string(),
                            );
                        }
                    }
                }
                Event::ProjectClosed(closed_root) => {
                    let task_id = Self::detached_index_task_id(closed_root);
                    self.index_tasks.remove(&task_id);
                    self.cancelled_index_tasks.remove(&task_id);
                    self.cache.projects.remove(closed_root);
                    if self.last_project_root.as_deref() == Some(closed_root.as_str()) {
                        self.last_project_root = None;
                    }
                    self.runtime_instances
                        .retain(|i| i.project_root.as_deref() != Some(closed_root.as_str()));
                    if self.cache.projects.is_empty() {
                        self.discovered_run_urls.clear();
                        self.discovered_run_profiles.clear();
                    }
                }
                Event::Other { kind, data } if kind == "task-cancelled" => {
                    let task_id = serde_json::from_str::<String>(data)
                        .unwrap_or_else(|_| data.trim().trim_matches('"').to_owned());
                    if !task_id.is_empty() {
                        self.index_tasks.remove(&task_id);
                        self.cancelled_index_tasks.insert(task_id);
                    }
                }
                Event::Other { kind, .. } if kind == "settings-changed" => {
                    settings_dirty = true;
                }
                Event::Other { kind, data } if kind == "build-synced" => {
                    let sync_failed = serde_json::from_str::<Value>(data)
                        .ok()
                        .and_then(|v| v.get("ok").and_then(Value::as_bool))
                        == Some(false);
                    if !sync_failed
                        && let Some(project) = self.resolve_project(Some(ctx))
                        && let Ok(root) = project.root()
                    {
                        let starters = detect_starters(&project);
                        let generation = project.generation().ok();
                        let model = self.cache.get_or_init(&root);
                        model.starters = starters;
                        model.last_generation = generation;
                        model.metadata_rev = model.metadata_rev.wrapping_add(1);
                        model_dirty = true;
                    }
                }
                Event::Other { kind, data } if kind == "java-classes-redefined" => {
                    if let Ok(v) = serde_json::from_str::<Value>(data) {
                        self.last_hotswap = Some(v);
                        if let Some(root) = self.current_root()
                            && let Some(model) = self.cache.projects.get_mut(&root)
                        {
                            model.graph_dirty = true;
                        }
                        if self.webview_ready || !self.open_web_tabs.is_empty() {
                            let root = self.current_root();
                            self.probe_runtime(root.as_deref());
                        }
                        model_dirty = true;
                    }
                }
                Event::Other { kind, data } if kind == "run-output" => {
                    if self.ingest_run_output_chunk(data) {
                        model_dirty = true;
                    }
                }
                _ => {}
            }
        }

        if settings_dirty {
            self.sync_console_rules();
            let root = self.current_root();
            self.update_status_bar(root.as_deref());
            self.refresh_open_line_markers(Some(ctx), root.as_deref());
            if self.webview_ready || !self.open_web_tabs.is_empty() {
                self.push_snapshot_to_webview(root.as_deref());
            }
        } else if model_dirty {
            let root = self.current_root();
            self.update_status_bar(root.as_deref());
            self.refresh_open_line_markers(Some(ctx), root.as_deref());
            host::refresh_view("spring-services");
            let is_scanned = root
                .as_deref()
                .and_then(|r| self.cache.projects.get(r))
                .is_some_and(|m| m.scanned);
            if (self.webview_ready || !self.open_web_tabs.is_empty()) && is_scanned {
                self.push_snapshot_to_webview(root.as_deref());
            }
        }
    }

    fn run_command(
        &mut self,
        id: &str,
        ctx: &Invocation,
        arg: Option<&str>,
    ) -> Result<Option<String>, Error> {
        let zh = is_zh();
        match id {
            "open" => {
                self.open_webview_tab("beans", json!({}), Some(ctx));
                Ok(None)
            }
            "open-in-tab" => {
                let tab = arg.unwrap_or("beans");
                self.open_editor_tab(tab, json!({}), Some(ctx));
                Ok(None)
            }
            "open-beans" => {
                self.open_webview_tab("beans", json!({ "beanId": arg }), Some(ctx));
                Ok(None)
            }
            "open-endpoints" => {
                self.open_webview_tab("endpoints", json!({}), Some(ctx));
                Ok(None)
            }
            "open-config" => {
                self.open_webview_tab("config", json!({}), Some(ctx));
                Ok(None)
            }
            "open-data" => {
                self.open_webview_tab("data", json!({}), Some(ctx));
                Ok(None)
            }
            "open-runtime" => {
                let root = self.ensure_active_scanned(Some(ctx), false, false);
                self.probe_runtime(root.as_deref());
                host::refresh_view("spring-services");
                let inst_arg = arg
                    .and_then(|raw| {
                        let t = raw.trim();
                        if t.starts_with('{') {
                            serde_json::from_str::<Value>(t)
                                .ok()
                                .and_then(|v| v.get("id").and_then(Value::as_str).map(str::to_owned))
                        } else {
                            Some(t.to_owned())
                        }
                    });
                self.open_webview_tab("runtime", json!({ "instanceId": inst_arg }), Some(ctx));
                Ok(None)
            }
            "refresh-index" => {
                let root = self.ensure_active_scanned(Some(ctx), true, true);
                self.update_status_bar(root.as_deref());
                self.refresh_open_line_markers(Some(ctx), root.as_deref());
                host::refresh_view("spring-services");
                self.push_snapshot_to_webview(root.as_deref());
                let (beans, endpoints) = root
                    .as_deref()
                    .and_then(|r| self.cache.projects.get(r))
                    .map(|m| (m.all_beans().len(), m.all_endpoints().len()))
                    .unwrap_or((0, 0));
                host::notify(
                    NotificationLevel::Info,
                    "Spring Index",
                    &if zh {
                        format!("索引已刷新：发现 {beans} 个 Bean，{endpoints} 个端点。")
                    } else {
                        format!(
                            "Spring project index refreshed: {beans} bean(s), {endpoints} endpoint(s)."
                        )
                    },
                );
                Ok(Some(format!("{beans}:{endpoints}")))
            }
            "switch-profile" => self.cmd_switch_profile(ctx, arg),
            "compare-profiles" => self.cmd_compare_profiles(ctx, arg),
            "convert-yaml-properties" => self.cmd_convert_yaml_properties(ctx),
            "convert-field-to-constructor" => self.cmd_convert_field_to_constructor(ctx),
            "inspect-bean-at-caret" => {
                let mut bean_id = arg.map(str::to_owned);
                if bean_id.is_none()
                    && let Some(ed) = ctx.editor()
                    && let Ok(doc) = ed.document()
                {
                    let root = self
                        .ensure_active_scanned(Some(ctx), false, false)
                        .unwrap_or_default();
                    let prof = self.active_profile_for_root(Some(&root));
                    self.cache.update_file(
                        &root,
                        &ed.path(),
                        &ed.language(),
                        &doc.text,
                        prof.as_deref(),
                    );
                    let at = ed
                        .selections()
                        .ok()
                        .and_then(|s| s.into_iter().next())
                        .map(|r| r.start)
                        .unwrap_or_default();
                    if let Some(model) = self.cache.projects.get(&root)
                        && let Some(facts) = model.files.get(&ed.path())
                    {
                        bean_id = facts
                            .beans
                            .iter()
                            .find(|b| b.line == at.line || position_contains(b.decl_range, at))
                            .map(|b| b.id.clone())
                            .or_else(|| facts.beans.first().map(|b| b.id.clone()));
                    }
                }
                self.open_webview_tab("beans", json!({ "beanId": bean_id }), Some(ctx));
                Ok(bean_id)
            }
            "navigate-bean-candidates" => self.cmd_navigate_bean_candidates(ctx),
            "copy-endpoint-url" => {
                let Some((ep, base_host, ctx_path)) = self.find_endpoint_for_command(ctx, arg)
                else {
                    return Ok(None);
                };
                let full_path = join_context_path(&ctx_path, &ep.full_path);
                let url = format!("{base_host}{full_path}");
                host::copy_to_clipboard(&url)?;
                host::notify(
                    NotificationLevel::Info,
                    "Spring Web",
                    &format!("Copied: {url}"),
                );
                Ok(Some(url))
            }
            "copy-endpoint-curl" => {
                let Some((ep, base_host, ctx_path)) = self.find_endpoint_for_command(ctx, arg)
                else {
                    return Ok(None);
                };
                let curl = format_curl(&ep, &base_host, &ctx_path);
                host::copy_to_clipboard(&curl)?;
                host::notify(
                    NotificationLevel::Info,
                    "Spring Web",
                    &format!("Copied: {curl}"),
                );
                Ok(Some(curl))
            }
            "explain-cron" => self.cmd_explain_cron(ctx, arg),
            "sync-datasource" => {
                let project = self
                    .resolve_project(Some(ctx))
                    .ok_or_else(|| Error::NotFound("No open project".into()))?;
                let root = self.ensure_project_scanned(&project, false, false);
                let prof = self.active_profile_for_root(Some(&root));
                let model = self
                    .cache
                    .projects
                    .get(&root)
                    .ok_or_else(|| Error::NotFound("Spring model unavailable".into()))?;
                match sync_datasource_to_openidea(&project, model, prof.as_deref()) {
                    Ok(name) => {
                        host::notify(
                            NotificationLevel::Info,
                            "Spring Datasource",
                            &if zh {
                                format!("已同步数据源 `{name}` 到 Database 工具窗口。")
                            } else {
                                format!("Synced datasource `{name}` to Database tool window.")
                            },
                        );
                        Ok(Some(name))
                    }
                    Err(err) => {
                        host::notify(NotificationLevel::Warning, "Spring Datasource", &err);
                        Err(Error::Failed(err))
                    }
                }
            }
            "connect-actuator" => {
                let clean_arg = arg.filter(|raw| !raw.trim_start().starts_with('{'));
                self.cmd_connect_actuator(ctx, clean_arg)
            }
            "refresh-runtime" => {
                let root = self.ensure_active_scanned(Some(ctx), false, false);
                self.probe_runtime(root.as_deref());
                host::refresh_view("spring-services");
                self.push_snapshot_to_webview(root.as_deref());
                Ok(Some(self.runtime_instances.len().to_string()))
            }
            "open-runtime-browser" => {
                if let Some(link_url) = arg
                    .and_then(|a| serde_json::from_str::<Value>(a.trim()).ok())
                    .and_then(|v| v.get("text").and_then(Value::as_str).map(str::trim).map(str::to_owned))
                    .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
                {
                    host::open_url(&link_url)?;
                    return Ok(Some(link_url));
                }
                if self.runtime_instances.is_empty() {
                    let root = self.ensure_active_scanned(Some(ctx), false, false);
                    self.probe_runtime(root.as_deref());
                }
                let clean_id = arg.map(|a| {
                    let t = a.trim();
                    let raw_id = if t.starts_with('{') {
                        serde_json::from_str::<Value>(t)
                            .ok()
                            .and_then(|v| v.get("id").and_then(Value::as_str).map(str::to_owned))
                            .unwrap_or_else(|| t.to_owned())
                    } else {
                        t.to_owned()
                    };
                    raw_id
                        .strip_prefix("app:")
                        .unwrap_or(&raw_id)
                        .to_owned()
                });
                let target = clean_id
                    .as_deref()
                    .and_then(|id| self.runtime_instances.iter().find(|i| i.id == id))
                    .or_else(|| self.runtime_instances.first());
                let url = if let Some(inst) = target {
                    if let Some(port) = inst.server_port {
                        format!("http://localhost:{port}{}", inst.context_path)
                    } else {
                        inst.base_url.clone()
                    }
                } else {
                    let root = self.ensure_active_scanned(Some(ctx), false, false);
                    let prof = self.active_profile_for_root(root.as_deref());
                    if let Some(m) = root.as_deref().and_then(|r| self.cache.projects.get(r)) {
                        let (base, ctx_path) = resolve_base_url(m, prof.as_deref());
                        format!("{base}{ctx_path}")
                    } else {
                        "http://localhost:8080".into()
                    }
                };
                host::open_url(&url)?;
                Ok(Some(url))
            }
            "toggle-console-highlight" => {
                let next = !self.is_console_highlighting_enabled();
                self.console_highlight_override = Some(next);
                self.persist_console_override();
                self.sync_console_rules();
                self.update_status_bar(self.current_root().as_deref());
                self.push_snapshot_to_webview(self.current_root().as_deref());
                host::notify(
                    NotificationLevel::Info,
                    "Spring Console",
                    if next {
                        if zh {
                            "已启用 Spring Boot 控制台日志高亮。"
                        } else {
                            "Spring Boot console highlighting enabled."
                        }
                    } else if zh {
                        "已禁用 Spring Boot 控制台日志高亮。"
                    } else {
                        "Spring Boot console highlighting disabled."
                    },
                );
                Ok(Some(next.to_string()))
            }
            "generate-jpa-entity" => self.cmd_generate_jpa_entity(ctx, arg),
            "open-settings" => {
                host::open_settings(None)?;
                Ok(None)
            }
            "open-permissions" => {
                host::open_permissions()?;
                Ok(None)
            }
            _ => Err(Error::NotFound(format!("Unknown command: {id}"))),
        }
    }
}

impl Views for SpringPlugin {
    fn render(
        &mut self,
        view: &str,
        _viewport: Option<Viewport>,
        ctx: &Invocation,
    ) -> Result<View, Error> {
        match view {
            "spring" | "spring-tab" => Ok(View::message("Spring & Spring Boot")),
            "spring-services" => {
                let root = self.ensure_active_scanned(Some(ctx), false, false);
                let model = root.as_deref().and_then(|r| self.cache.projects.get(r));
                Ok(render_services_view(model, &self.runtime_instances))
            }
            _ => Err(Error::NotFound(format!("Unknown view: {view}"))),
        }
    }

    fn handle(&mut self, view: &str, event: ViewEvent, ctx: &Invocation) -> Result<(), Error> {
        match view {
            "spring-services" => match event {
                ViewEvent::Button(ref id) if id == "refresh" => {
                    let root = self.ensure_active_scanned(Some(ctx), false, false);
                    self.probe_runtime(root.as_deref());
                    host::refresh_view("spring-services");
                    self.push_snapshot_to_webview(root.as_deref());
                    Ok(())
                }
                ViewEvent::Button(ref id) if id == "connect" => {
                    let _ = self.cmd_connect_actuator(ctx, None)?;
                    Ok(())
                }
                ViewEvent::Button(ref id) if id == "open-panel" => {
                    self.open_webview_tab("runtime", json!({}), Some(ctx));
                    Ok(())
                }
                ViewEvent::Activate(key) => {
                    if let Some(bean_id) = key.strip_prefix("static:") {
                        let root = self.ensure_active_scanned(Some(ctx), false, false);
                        if let Some(m) = root.as_deref().and_then(|r| self.cache.projects.get(r))
                            && let Some(b) = m.all_beans().into_iter().find(|x| x.id == bean_id)
                        {
                            let _ = host::open_location(
                                &b.file,
                                b.name_range.start.line,
                                b.name_range.start.character,
                            );
                        }
                    } else if let Some(inst_id) = key.strip_prefix("app:") {
                        self.open_webview_tab(
                            "runtime",
                            json!({ "instanceId": inst_id }),
                            Some(ctx),
                        );
                    }
                    Ok(())
                }
                _ => Ok(()),
            },
            "spring-tab" => {
                if let Some(tm) = event.tab_message() {
                    self.open_web_tabs.insert(tm.key.clone());
                    if let Ok(msg) = serde_json::from_str::<Value>(&tm.text) {
                        match msg.get("op").and_then(Value::as_str) {
                            Some("ready") => {
                                let root = self.ensure_active_scanned(Some(ctx), false, false);
                                let locale = effective_locale();
                                let snapshot = self.build_snapshot_json(root.as_deref());
                                let init = json!({
                                    "op": "init",
                                    "locale": locale,
                                    "pending": null,
                                    "snapshot": snapshot,
                                });
                                let _ = host::post_tab_message("spring-tab", &tm.key, &init.to_string());
                            }
                            Some("rpc") => {
                                let id = msg.get("id").cloned().unwrap_or(json!(0));
                                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                                let params = msg.get("params").cloned().unwrap_or(json!({}));
                                self.handle_webview_rpc_to(id, method, &params, ctx, Some(&tm.key));
                            }
                            _ => {}
                        }
                    }
                } else if let Some(vis) = event.tab_visibility() {
                    if vis.visible {
                        self.open_web_tabs.insert(vis.key.clone());
                        let root = self.current_root();
                        let snapshot = self.build_snapshot_json(root.as_deref());
                        let _ = host::post_tab_message(
                            "spring-tab",
                            &vis.key,
                            &json!({ "op": "snapshot", "snapshot": snapshot }).to_string(),
                        );
                    }
                } else if let Some(closed_key) = event.tab_closed() {
                    self.open_web_tabs.remove(&closed_key);
                }
                Ok(())
            }
            "spring" => {
                if let ViewEvent::Message(raw) = event
                    && let Ok(msg) = serde_json::from_str::<Value>(&raw)
                {
                    match msg.get("op").and_then(Value::as_str) {
                        Some("ready") => {
                            self.webview_ready = true;
                            let root = self.ensure_active_scanned(Some(ctx), false, false);
                            let locale = effective_locale();
                            let pending = self.pending_panel_action.take();
                            let snapshot = self.build_snapshot_json(root.as_deref());
                            let init = json!({
                                "op": "init",
                                "locale": locale,
                                "pending": pending,
                                "snapshot": snapshot,
                            });
                            let _ = host::post_view_message("spring", &init.to_string());
                        }
                        Some("rpc") => {
                            let id = msg.get("id").cloned().unwrap_or(json!(0));
                            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                            let params = msg.get("params").cloned().unwrap_or(json!({}));
                            self.handle_webview_rpc(id, method, &params, ctx);
                        }
                        _ => {}
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

impl Details for SpringPlugin {
    fn detail(&mut self, view: &str, key: &str, ctx: &Invocation) -> Result<Vec<Tab>, Error> {
        if view != "spring-services" {
            return Ok(Vec::new());
        }
        let root = self.ensure_active_scanned(Some(ctx), false, false);
        let model = root.as_deref().and_then(|r| self.cache.projects.get(r));
        Ok(render_service_details(key, model, &self.runtime_instances))
    }
}

impl DocumentIndexer for SpringPlugin {
    fn index(&mut self, doc: &IndexDoc) -> Edges {
        let root = self.project_root_for_path(&doc.path);
        let gates = self.feature_gates();
        build_document_index_edges(doc, &root, &mut self.cache, gates)
    }
}

impl Providers for SpringPlugin {
    fn completion(
        &mut self,
        doc: &ProviderDoc,
        at: Position,
        trigger: Option<&str>,
    ) -> Vec<CompletionItem> {
        if !should_index_path(&doc.path) {
            return Vec::new();
        }
        let prof = self.doc_profile(&doc.path, &doc.language, &doc.text);
        providers::completion(&mut self.cache, doc, at, trigger, prof.as_deref())
    }

    fn completion_list(
        &mut self,
        doc: &ProviderDoc,
        at: Position,
        trigger: Option<&str>,
    ) -> CompletionList {
        if !should_index_path(&doc.path) {
            return CompletionList {
                items: Vec::new(),
                incomplete: false,
            };
        }
        let prof = self.doc_profile(&doc.path, &doc.language, &doc.text);
        providers::completion_list(&mut self.cache, doc, at, trigger, prof.as_deref())
    }

    fn inline_completions(
        &mut self,
        doc: &ProviderDoc,
        at: Position,
    ) -> Vec<InlineSuggestion> {
        if !should_index_path(&doc.path) {
            return Vec::new();
        }
        let prof = self.doc_profile(&doc.path, &doc.language, &doc.text);
        providers::inline_completions(&mut self.cache, doc, at, prof.as_deref())
    }

    fn code_actions(&mut self, doc: &ProviderDoc, selection: Range) -> Vec<CodeAction> {
        if !should_index_path(&doc.path) {
            return Vec::new();
        }
        let prof = self.doc_profile(&doc.path, &doc.language, &doc.text);
        providers::code_actions(&mut self.cache, doc, selection, prof.as_deref())
    }

    fn resolve_code_action(
        &mut self,
        doc: &ProviderDoc,
        action: CodeAction,
    ) -> Result<CodeAction, Error> {
        let prof = self.doc_profile(&doc.path, &doc.language, &doc.text);
        providers::resolve_code_action(&mut self.cache, doc, action, prof.as_deref())
    }

    fn definition(&mut self, doc: &ProviderDoc, at: Position) -> Vec<Location> {
        if !should_index_path(&doc.path) {
            return Vec::new();
        }
        let prof = self.doc_profile(&doc.path, &doc.language, &doc.text);
        let gates = self.feature_gates();
        providers::definition(&mut self.cache, doc, at, prof.as_deref(), gates)
    }

    fn line_markers(&mut self, doc: &ProviderDoc) -> Vec<LineMarker> {
        if !should_index_path(&doc.path) {
            return Vec::new();
        }
        let prof = self.doc_profile(&doc.path, &doc.language, &doc.text);
        providers::line_markers(&mut self.cache, doc, prof.as_deref())
    }
}

impl CompletionResolveProvider for SpringPlugin {
    fn completion(
        &mut self,
        doc: &ProviderDoc,
        at: Position,
        trigger: Option<&str>,
    ) -> ResolvableCompletionList {
        if !should_index_path(&doc.path) {
            return ResolvableCompletionList {
                items: Vec::new(),
                incomplete: false,
            };
        }
        let prof = self.doc_profile(&doc.path, &doc.language, &doc.text);
        providers::resolvable_completion_list(&mut self.cache, doc, at, trigger, prof.as_deref())
    }

    fn resolve(
        &mut self,
        doc: &ProviderDoc,
        item: ResolvableCompletionItem,
    ) -> Result<CompletionItem, Error> {
        if !should_index_path(&doc.path) {
            return Ok(item.item);
        }
        let prof = self.doc_profile(&doc.path, &doc.language, &doc.text);
        Ok(providers::resolve_completion_item(
            &mut self.cache,
            doc,
            item,
            prof.as_deref(),
        ))
    }
}

impl HoverProvider for SpringPlugin {
    fn hover(&mut self, doc: &HoverDoc, at: Position) -> Option<Hover> {
        if !should_index_path(&doc.path) {
            return None;
        }
        let prof = self.doc_profile(&doc.path, &doc.language, &doc.text);
        hover_inlay::hover(&mut self.cache, doc, at, prof.as_deref(), is_zh())
    }
}

impl HoverAppendProvider for SpringPlugin {
    fn append_hover(&mut self, doc: &HoverDocumentation) -> Option<String> {
        let root = self.current_root();
        let prof = self.active_profile_for_root(root.as_deref());
        hover_inlay::append_hover(&self.cache, doc, root.as_deref(), prof.as_deref())
    }
}

impl InlayHints for SpringPlugin {
    fn inlay_hints(
        &mut self,
        doc: &openidea_plugin::inlay_hints::Document,
        range: Range,
    ) -> Vec<InlayHint> {
        if !should_index_path(&doc.path) {
            return Vec::new();
        }
        let prof = self.doc_profile(&doc.path, &doc.language, &doc.text);
        hover_inlay::inlay_hints(
            &mut self.cache,
            doc,
            range,
            prof.as_deref(),
            Self::prefs_inlay(),
            is_zh(),
        )
    }
}

impl DiagnosticsProvider for SpringPlugin {
    fn diagnostics(&mut self, doc: &DiagnosticsDoc) -> Vec<Diagnostic> {
        if !should_index_path(&doc.path) {
            return Vec::new();
        }
        let prof = self.doc_profile(&doc.path, &doc.language, &doc.text);
        let enabled = host::setting_bool("diagnosticsEnabled").unwrap_or(true);
        let warn_field = host::setting_bool("warnFieldInjection").unwrap_or(true);
        let warn_unknown = host::setting_bool("warnUnknownProperties").unwrap_or(true);
        diagnostics::compute_diagnostics(
            &mut self.cache,
            doc,
            prof.as_deref(),
            enabled,
            warn_field,
            warn_unknown,
        )
    }
}

impl EndpointsProvider for SpringPlugin {
    fn endpoints(&mut self, ctx: &Invocation) -> Result<Vec<Endpoint>, Error> {
        let root = self
            .ensure_active_scanned(Some(ctx), false, false)
            .ok_or_else(|| Error::NotFound("No open Spring project".into()))?;
        let prof = self.active_profile_for_root(Some(&root));
        let Some(model) = self.cache.projects.get(&root) else {
            return Ok(Vec::new());
        };
        Ok(endpoints_for_host_provider(model, prof.as_deref()))
    }
}

impl SearchProvider for SpringPlugin {
    fn search(
        &mut self,
        category: &str,
        query: &str,
        limit: u32,
        ctx: &Invocation,
    ) -> Result<SearchPage, Error> {
        let root = self.ensure_active_scanned(Some(ctx), false, false);
        let prof = self.active_profile_for_root(root.as_deref());
        let Some(model) = root.as_deref().and_then(|r| self.cache.projects.get(r)) else {
            return Ok(SearchPage::default());
        };
        Ok(search_category(
            model,
            prof.as_deref(),
            category,
            query,
            limit,
        ))
    }
}

impl LanguageFeatures for SpringPlugin {
    fn implementation(&mut self, doc: &LangDoc, at: Position) -> Vec<Location> {
        if !should_index_path(&doc.path) {
            return Vec::new();
        }
        let prof = self.doc_profile(&doc.path, &doc.language, &doc.text);
        language_features::implementation(&mut self.cache, doc, at, prof.as_deref())
    }

    fn document_links(&mut self, doc: &LangDoc) -> Vec<DocumentLink> {
        if !should_index_path(&doc.path) {
            return Vec::new();
        }
        let prof = self.doc_profile(&doc.path, &doc.language, &doc.text);
        language_features::document_links(&mut self.cache, doc, prof.as_deref())
    }

    fn gutter_actions(&mut self, doc: &LangDoc) -> Vec<GutterAction> {
        if !should_index_path(&doc.path) {
            return Vec::new();
        }
        let prof = self.doc_profile_without_scan(&doc.path);
        let gates = self.feature_gates();
        language_features::gutter_actions(&mut self.cache, doc, prof.as_deref(), gates)
    }
}

impl Injections for SpringPlugin {
    fn injections(&mut self, doc: &LangDoc) -> Vec<Injection> {
        if !should_index_path(&doc.path) {
            return Vec::new();
        }
        let prof = self.doc_profile_without_scan(&doc.path);
        language_features::sql_injections(&mut self.cache, doc, prof.as_deref())
    }
}

impl FileActions for SpringPlugin {
    fn file_actions(&mut self, doc: &ProviderDoc, selection: Range) -> Vec<FileAction> {
        if !should_index_path(&doc.path) {
            return Vec::new();
        }
        let prof = self.doc_profile(&doc.path, &doc.language, &doc.text);
        language_features::file_actions(&mut self.cache, doc, selection, prof.as_deref())
    }
}

impl RunAnything for SpringPlugin {
    fn suggest(&mut self, project: &str, prefix: &str, text: &str) -> Vec<RunAnythingItem> {
        let trimmed = text.trim();
        let query = trimmed
            .strip_prefix(prefix)
            .unwrap_or(trimmed)
            .trim()
            .to_ascii_lowercase();
        let mut items = Vec::new();
        for (cmd, desc) in [
            ("graph", "Open Spring Beans & Dependency Graph"),
            ("endpoints", "Open Spring Endpoints Explorer"),
            ("config", "Open Spring Boot Config & Profiles"),
            ("data", "Open Spring Data JPA, SpEL & Cron"),
            ("runtime", "Open Runtime & Actuator Monitor"),
            ("refresh", "Refresh Spring Project Index"),
            ("settings", "Open Spring Settings"),
        ] {
            let line = format!("{prefix} {cmd}");
            if query.is_empty() || line.to_ascii_lowercase().contains(&query) {
                items.push(RunAnythingItem {
                    label: cmd.to_owned(),
                    detail: Some(desc.to_owned()),
                    line: Some(line),
                });
            }
        }
        if let Some(m) = self.cache.projects.get(project) {
            for prof in m.all_profiles() {
                let line = format!("{prefix} profile {prof}");
                if query.is_empty() || line.to_ascii_lowercase().contains(&query) {
                    items.push(RunAnythingItem {
                        label: format!("profile {prof}"),
                        detail: Some("Switch active Spring profile".to_owned()),
                        line: Some(line),
                    });
                }
            }
        }
        items.truncate(100);
        items
    }

    fn run(&mut self, project: &str, prefix: &str, line: &str) -> bool {
        let trimmed = line.trim();
        let rest = trimmed.strip_prefix(prefix).unwrap_or(trimmed).trim();
        let (sub, arg) = match rest.split_once(char::is_whitespace) {
            Some((s, a)) => (s.trim().to_ascii_lowercase(), a.trim()),
            None => (rest.to_ascii_lowercase(), ""),
        };
        match sub.as_str() {
            "" | "graph" | "beans" => {
                self.open_webview_tab("beans", json!({}), None);
                true
            }
            "endpoints" => {
                self.open_webview_tab("endpoints", json!({}), None);
                true
            }
            "config" => {
                self.open_webview_tab("config", json!({}), None);
                true
            }
            "data" => {
                self.open_webview_tab("data", json!({}), None);
                true
            }
            "runtime" | "actuator" => {
                self.probe_runtime(Some(project));
                self.open_webview_tab("runtime", json!({}), None);
                true
            }
            "profile" => {
                if !arg.is_empty() {
                    self.set_profile(Some(project.to_owned()), Some(arg.to_owned()));
                    true
                } else {
                    self.open_webview_tab("config", json!({}), None);
                    true
                }
            }
            "refresh" => {
                if let Some(p) = host::project_of(project) {
                    let _ = self.ensure_project_scanned(&p, true, false);
                    host::refresh_view("spring-services");
                    self.push_snapshot_to_webview(Some(project));
                }
                true
            }
            "settings" => {
                let _ = host::open_settings(None);
                true
            }
            _ => {
                self.open_webview_tab("beans", json!({}), None);
                true
            }
        }
    }
}

fn extract_port_from_boot_log(line: &str) -> Option<u16> {
    let lower = line.to_ascii_lowercase();
    let idx = lower.find("started on port")?;
    let rest = &line[idx + "started on port".len()..];
    let digits: String = rest
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse::<u16>().ok().filter(|&p| p > 0)
}

fn extract_context_path_from_boot_log(line: &str) -> String {
    let lower = line.to_ascii_lowercase();
    let Some(idx) = lower.find("with context path '") else {
        return String::new();
    };
    let rest = &line[idx + "with context path '".len()..];
    let Some(end) = rest.find('\'') else {
        return String::new();
    };
    let raw = rest[..end].trim();
    if raw.is_empty() || raw == "/" {
        String::new()
    } else if raw.starts_with('/') {
        raw.trim_end_matches('/').to_owned()
    } else {
        format!("/{}", raw.trim_end_matches('/'))
    }
}

#[allow(dead_code)]
fn _keep_unused_imports(_: BTreeSet<String>) {}

// Keep `providers` before `completion_list` and `inline_completions` so wit-bindgen
// emits `editor-providers` metadata before extension worlds during linking.
register_plugin!(
    SpringPlugin,
    views,
    details,
    indexing,
    hover,
    hover_append,
    providers,
    inline_completions,
    inlay_hints,
    diagnostics,
    endpoints,
    search,
    language_features,
    injections,
    file_actions,
    run_anything,
    completion_list,
    completion_resolve
);

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;

    fn sample_service_java() -> &'static str {
        r#"package com.example.demo;

import org.springframework.stereotype.Service;
import org.springframework.beans.factory.annotation.Autowired;

@Service
public class OrderService {
    @Autowired
    private PaymentClient paymentClient;
}
"#
    }

    fn sample_repos_java() -> &'static str {
        r#"package com.example.demo;

import org.springframework.stereotype.Component;
import org.springframework.data.jpa.repository.JpaRepository;
import org.springframework.data.jpa.repository.Query;
import org.springframework.web.bind.annotation.RestController;
import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.service.annotation.HttpExchange;
import org.springframework.web.service.annotation.GetExchange;
import jakarta.persistence.Entity;
import jakarta.persistence.Id;

@Component("stripeClient")
public class StripeClient implements PaymentClient {}

@Entity
public class Order {
    @Id
    private Long id;
    private String status;
}

public interface OrderRepo extends JpaRepository<Order, Long> {
    @Query("SELECT o FROM Order o WHERE o.status = :status")
    java.util.List<Order> findActive(String status);
}

@RestController
public class OrderMvcController {
    @GetMapping("/api/orders")
    public String list() { return "ok"; }
}

@HttpExchange("/remote")
public interface RemoteClient {
    @GetExchange("/ping")
    String ping();
}
"#
    }

    fn sample_yaml() -> &'static str {
        "server:\n  port: 9091\n  servlet:\n    context-path: /api\nspring:\n  profiles:\n    active: dev\n"
    }

    fn seed_project(mock: &MockHost) {
        mock.add_file(
            "/project/src/main/java/com/example/demo/OrderService.java",
            sample_service_java(),
        );
        mock.add_file(
            "/project/src/main/java/com/example/demo/Components.java",
            sample_repos_java(),
        );
        mock.add_file("/project/src/main/resources/application.yml", sample_yaml());
        mock.add_file(
            "/project/src/main/resources/application-dev.yml",
            "server:\n  port: 8099\n",
        );
    }

    #[test]
    fn activate_sets_console_rules_subscriptions_and_status_menu() {
        let mock = MockHost::install();
        seed_project(&mock);
        let mut plugin = SpringPlugin::default();
        let ctx = Context {
            plugin_id: "ruyimg.spring".into(),
            plugin_version: "0.1.0".into(),
            api_version: "1.15".into(),
            capabilities: vec!["project.read".into(), "storage".into(), "events".into()],
        };
        plugin.activate(&ctx).unwrap();
        assert!(!mock.console_rules().is_empty());
        assert!(mock.subscriptions().contains(&EventKind::FileSaved));
        assert!(mock.subscriptions().contains(&EventKind::SettingsChanged));
        assert!(mock.status_items().contains_key(STATUS_BAR_ID));
        assert!(!mock.status_menu(STATUS_BAR_ID).is_empty());
    }

    #[test]
    fn switch_profile_persists_and_updates_status_bar() {
        let mock = MockHost::install();
        seed_project(&mock);
        let mut plugin = SpringPlugin::default();
        let inv = mock.invocation();
        let res = plugin
            .run_command("switch-profile", &inv, Some("dev"))
            .unwrap();
        assert_eq!(res.as_deref(), Some("dev"));
        assert_eq!(
            mock.status_items()
                .get(STATUS_BAR_ID)
                .map(|s| s.text.as_str()),
            Some("")
        );
        assert!(
            mock.status_items()
                .get(STATUS_BAR_ID)
                .and_then(|s| s.tooltip.as_deref())
                .is_some_and(|t| t.contains("dev"))
        );
        assert!(mock.storage().contains_key(STORAGE_PROFILES_KEY));
    }

    #[test]
    fn commands_convert_yaml_and_field_injection() {
        let mock = MockHost::install();
        let mut plugin = SpringPlugin::default();
        let inv = mock.invocation();

        mock.open_editor(
            "/project/src/main/java/com/example/demo/OrderService.java",
            "java",
            sample_service_java(),
            &[(7, 4, 7, 4)],
        );
        let out = plugin
            .run_command("convert-field-to-constructor", &inv, None)
            .unwrap();
        assert_eq!(out.as_deref(), Some("converted"));
        assert!(
            mock.editor_text()
                .contains("public OrderService(PaymentClient paymentClient)")
        );

        let multiple_classes = "class Plain {}\nclass Injectable { @Autowired Repo repo; }\n";
        mock.open_editor(
            "/project/src/main/java/com/example/demo/Multiple.java",
            "java",
            multiple_classes,
            &[(0, 3, 0, 3)],
        );
        let skipped = plugin
            .run_command("convert-field-to-constructor", &inv, None)
            .unwrap();
        assert_eq!(skipped, None);
        assert_eq!(mock.editor_text(), multiple_classes);

        mock.open_editor(
            "/project/src/main/resources/application.yml",
            "yaml",
            "server:\n  port: 8081\n",
            &[(0, 0, 0, 0)],
        );
        let conv = plugin
            .run_command("convert-yaml-properties", &inv, None)
            .unwrap();
        assert_eq!(conv.as_deref(), Some("properties"));
    }

    #[test]
    fn endpoints_provider_only_emits_webflux_and_http_exchange() {
        let mock = MockHost::install();
        seed_project(&mock);
        let mut plugin = SpringPlugin::default();
        let inv = mock.invocation();
        let eps = plugin.endpoints(&inv).unwrap();
        assert!(eps.iter().any(|e| e.path.contains("/remote/ping")));
        assert!(!eps.iter().any(|e| e.path.ends_with("/orders")));
    }

    #[test]
    fn search_provider_returns_beans_and_config() {
        let mock = MockHost::install();
        seed_project(&mock);
        let mut plugin = SpringPlugin::default();
        let inv = mock.invocation();

        let beans = plugin
            .search("spring-beans", "OrderService", 20, &inv)
            .unwrap();
        assert!(beans.items.iter().any(|i| i.title.contains("OrderService")));

        let cfg = plugin
            .search("spring-config", "server.port", 20, &inv)
            .unwrap();
        assert!(cfg.items.iter().any(|i| i.title.contains("server.port")));
    }

    #[test]
    fn indexing_injections_and_file_actions_work() {
        let mock = MockHost::install();
        seed_project(&mock);
        let mut plugin = SpringPlugin::default();

        let idx_doc = IndexDoc {
            path: "/project/src/main/java/com/example/demo/OrderService.java".into(),
            text: sample_service_java().into(),
            symbols: Vec::new(),
        };
        let edges = plugin.index(&idx_doc);
        assert!(!edges.definitions.is_empty());
        assert!(!edges.references.is_empty());

        let repo_doc = LangDoc {
            path: "/project/src/main/java/com/example/demo/Components.java".into(),
            language: "java".into(),
            version: 1,
            text: sample_repos_java().into(),
        };
        let sql = plugin.injections(&repo_doc);
        assert_eq!(sql.len(), 1);
        assert_eq!(sql[0].language, "sql");

        let prof_src = "@Profile(\"staging\")\n@Service\npublic class StagingSvc {}\n";
        let fa_doc = ProviderDoc {
            path: "/project/src/main/java/com/example/demo/StagingSvc.java".into(),
            language: "java".into(),
            version: 1,
            text: prof_src.into(),
        };
        let actions = plugin.file_actions(
            &fa_doc,
            Range::new(Position::new(0, 0), Position::new(0, 5)),
        );
        assert!(
            actions
                .iter()
                .any(|a| a.title.contains("application-staging.yml"))
        );
    }

    #[test]
    fn services_view_details_and_webview_rpc_work() {
        let mock = MockHost::install();
        seed_project(&mock);
        let mut plugin = SpringPlugin::default();
        let inv = mock.invocation();

        let view = plugin.render("spring-services", None, &inv).unwrap();
        assert!(matches!(
            view.body,
            openidea_plugin::views::Body::Message(_)
        ));

        // Inject a demo Main Boot app: disabled by default (showStaticBootAppsInServices=false), enabled on opt-in
        let boot_app =
            "package com.example.demo;\n@SpringBootApplication\npublic class DemoApplication {}\n";
        mock.add_file(
            "/project/src/main/java/com/example/demo/DemoApplication.java",
            boot_app,
        );
        plugin.run_command("refresh-index", &inv, None).unwrap();
        let view_default = plugin.render("spring-services", None, &inv).unwrap();
        assert!(matches!(
            view_default.body,
            openidea_plugin::views::Body::Message(_)
        ));
        mock.set_setting("showStaticBootAppsInServices", "true");
        let view2 = plugin.render("spring-services", None, &inv).unwrap();
        assert!(matches!(view2.body, openidea_plugin::views::Body::Tree(ref t) if !t.is_empty()));

        plugin
            .handle(
                "spring",
                ViewEvent::Message(r#"{"op":"ready"}"#.into()),
                &inv,
            )
            .unwrap();
        plugin
            .handle(
                "spring",
                ViewEvent::Message(r#"{"op":"rpc","id":1,"method":"cron.explain","params":{"expression":"0 0/15 * * * *"}}"#.into()),
                &inv,
            )
            .unwrap();
        plugin
            .handle(
                "spring",
                ViewEvent::Message(r##"{"op":"rpc","id":2,"method":"spel.validate","params":{"expression":"#{@stripeClient.charge()}"}}"##.into()),
                &inv,
            )
            .unwrap();
        plugin
            .handle(
                "spring",
                ViewEvent::Message(r#"{"op":"rpc","id":3,"method":"config.convert","params":{"format":"yaml","text":"server:\n  port: 9000\n"}}"#.into()),
                &inv,
            )
            .unwrap();

        let tabs = plugin.detail("spring-services", "unknown", &inv).unwrap();
        assert_eq!(tabs.len(), 1);
    }

    #[test]
    fn refuses_unsafe_ctor_refactor_and_preserves_yaml_sequences_via_sdk_handlers() {
        let mock = MockHost::install();
        let mut plugin = SpringPlugin::default();
        let inv = mock.invocation();

        // 1. Existing constructor -> command returns None, editor text unchanged, CodeAction omitted
        let example_java = concat!(
            "package com.example;\n",
            "import org.springframework.beans.factory.annotation.Autowired;\n",
            "public class Example {\n",
            "    @Autowired private Repo repo;\n",
            "    public Example() { System.out.println(\"startup work\"); }\n",
            "}\n",
        );
        mock.open_editor(
            "/project/src/main/java/com/example/Example.java",
            "java",
            example_java,
            &[(3, 4, 3, 4)],
        );
        let res = plugin
            .run_command("convert-field-to-constructor", &inv, None)
            .unwrap();
        assert_eq!(res, None);
        assert_eq!(mock.editor_text(), example_java);

        let java_actions = plugin.code_actions(
            &ProviderDoc {
                path: "/project/src/main/java/com/example/Example.java".into(),
                version: 1,
                language: "java".into(),
                text: example_java.into(),
            },
            openidea_plugin::Range {
                start: openidea_plugin::Position {
                    line: 3,
                    character: 4,
                },
                end: openidea_plugin::Position {
                    line: 3,
                    character: 4,
                },
            },
        );
        assert!(
            !java_actions
                .iter()
                .any(|a| a.title.contains("constructor injection")),
            "must not offer field-to-constructor code action when class already defines a constructor"
        );

        // 2. YAML mapping sequences -> CodeAction emits indexed Spring keys (servers[0].host, servers[1].port)
        let app_yml = "servers:\n  - host: api.example.test\n    port: 8080\n  - host: backup.example.test\n    port: 8081\n";
        let yml_actions = plugin.code_actions(
            &ProviderDoc {
                path: "/project/src/main/resources/application.yml".into(),
                version: 1,
                language: "yaml".into(),
                text: app_yml.into(),
            },
            openidea_plugin::Range {
                start: openidea_plugin::Position {
                    line: 0,
                    character: 0,
                },
                end: openidea_plugin::Position {
                    line: 0,
                    character: 0,
                },
            },
        );
        let convert_action = yml_actions
            .iter()
            .find(|a| a.title == "Spring Boot: Convert YAML to .properties format")
            .expect("expected YAML conversion code action");
        // Conversion stays lazy: resolving opens a new .converted.properties preview and
        // never replaces the original .yml document with a different syntax.
        assert!(convert_action.edits.is_empty());
        assert_eq!(
            convert_action.data.as_deref(),
            Some("convert-config:properties")
        );
        let resolved_action = plugin
            .resolve_code_action(
                &ProviderDoc {
                    path: "/project/src/main/resources/application.yml".into(),
                    version: 1,
                    language: "yaml".into(),
                    text: app_yml.into(),
                },
                convert_action.clone(),
            )
            .unwrap();
        assert!(resolved_action.edits.is_empty());
        let converted_text = crate::parser_config::yaml_to_properties(app_yml).unwrap();
        assert_eq!(
            converted_text,
            "servers[0].host=api.example.test\nservers[0].port=8080\nservers[1].host=backup.example.test\nservers[1].port=8081\n"
        );

        // Invalid YAML -> conversion code action must not be offered
        let invalid_yml_actions = plugin.code_actions(
            &ProviderDoc {
                path: "/project/src/main/resources/application.yml".into(),
                version: 1,
                language: "yaml".into(),
                text: "servers: !bad [unclosed\n".into(),
            },
            openidea_plugin::Range {
                start: openidea_plugin::Position {
                    line: 0,
                    character: 0,
                },
                end: openidea_plugin::Position {
                    line: 0,
                    character: 0,
                },
            },
        );
        assert!(
            !invalid_yml_actions
                .iter()
                .any(|a| a.title == "Spring Boot: Convert YAML to .properties format")
        );
    }

    #[test]
    fn document_indexer_does_not_trigger_full_project_scan() {
        let mock = MockHost::install();
        seed_project(&mock);
        let mut plugin = SpringPlugin::default();

        let idx_doc = IndexDoc {
            path: "/project/src/main/java/com/example/demo/OrderService.java".into(),
            text: sample_service_java().into(),
            symbols: Vec::new(),
        };
        let edges = plugin.index(&idx_doc);
        assert!(!edges.definitions.is_empty());

        let model = plugin
            .cache
            .projects
            .get("/project")
            .expect("project entry");
        assert!(
            !model.scanned,
            "DocumentIndexer::index must not run scan_project"
        );
        assert_eq!(model.files.len(), 1);
    }

    #[test]
    fn large_files_changed_batch_invalidates_cache_before_deferred_scan() {
        let mock = MockHost::install();
        let mut paths = Vec::with_capacity(201);
        for i in 0..201usize {
            let path = format!("/project/src/main/java/com/example/Svc{i:03}.java");
            let src = format!(
                "package com.example;\nimport org.springframework.stereotype.Service;\n@Service\npublic class OldSvc{i:03} {{}}\n"
            );
            mock.add_file(&path, &src);
            paths.push(path);
        }

        let mut plugin = SpringPlugin::default();
        let inv = mock.invocation();

        // Initial panel open scans all 201 files
        plugin
            .handle(
                "spring",
                ViewEvent::Message(r#"{"op":"ready"}"#.into()),
                &inv,
            )
            .unwrap();
        let init1_raw = mock
            .view_messages()
            .into_iter()
            .rev()
            .find(|(v, m)| v == "spring" && m.contains(r#""op":"init""#))
            .map(|(_, m)| m)
            .expect("initial init view message");
        let init1: Value = serde_json::from_str(&init1_raw).unwrap();
        let beans1 = init1["snapshot"]["beans"].as_array().unwrap();
        assert_eq!(beans1.len(), 201);
        assert!(beans1.iter().any(|b| b["className"] == "OldSvc000"));
        assert!(beans1.iter().any(|b| b["className"] == "OldSvc200"));
        assert!(
            !beans1
                .iter()
                .any(|b| b["className"].as_str().unwrap_or("").starts_with("NewSvc"))
        );

        // Seed an extra cached entry (not on disk) to verify `removed` invalidation too
        let removed_path = "/project/src/main/java/com/example/RemovedSvc.java".to_owned();
        plugin.cache.update_file_lazy(
            "/project",
            &removed_path,
            "java",
            "package com.example;\n@Service\npublic class RemovedSvc {}\n",
        );

        // Replace all 201 files on disk and deliver one >200-file FilesChanged batch
        for (i, path) in paths.iter().enumerate() {
            let new_src = format!(
                "package com.example;\nimport org.springframework.stereotype.Service;\n@Service\npublic class NewSvc{i:03} {{}}\n"
            );
            mock.add_file(path, &new_src);
        }
        plugin.handle_events(
            &[Event::FilesChanged(openidea_plugin::FilesChanged {
                created: Vec::new(),
                modified: paths.clone(),
                removed: vec![removed_path.clone()],
                ..Default::default()
            })],
            &inv,
        );

        {
            let model = plugin.cache.projects.get("/project").unwrap();
            assert!(!model.scanned);
            assert!(!model.files.contains_key(&removed_path));
            assert!(!model.file_hashes.contains_key(&removed_path));
            for path in &paths {
                assert!(!model.files.contains_key(path));
                assert!(!model.file_hashes.contains_key(path));
            }
        }

        // Reopening the Spring panel triggers deferred scan and reflects all 201 updated beans
        plugin
            .handle(
                "spring",
                ViewEvent::Message(r#"{"op":"ready"}"#.into()),
                &inv,
            )
            .unwrap();
        let init2_raw = mock
            .view_messages()
            .into_iter()
            .rev()
            .find(|(v, m)| v == "spring" && m.contains(r#""op":"init""#))
            .map(|(_, m)| m)
            .expect("reopened init view message");
        let init2: Value = serde_json::from_str(&init2_raw).unwrap();
        let beans2 = init2["snapshot"]["beans"].as_array().unwrap();
        assert_eq!(beans2.len(), 201);
        assert!(beans2.iter().any(|b| b["className"] == "NewSvc000"));
        assert!(beans2.iter().any(|b| b["className"] == "NewSvc200"));
        assert!(
            !beans2
                .iter()
                .any(|b| b["className"].as_str().unwrap_or("").starts_with("OldSvc"))
        );
        assert!(!beans2.iter().any(|b| b["className"] == "RemovedSvc"));
        assert!(plugin.cache.projects.get("/project").unwrap().scanned);
    }

    #[test]
    fn mock_host_spring_api21_dedup_jpa_gen_completion_list_caret_and_run_anything() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read",
            "project.write",
            "database.schema",
            "editor.read",
            "storage",
            "events",
        ]);
        seed_project(&mock);
        let mut plugin = SpringPlugin::default();
        let inv = mock.invocation();

        // 1. Java bean gutter/marker deduplication defaults to false (keeps Qualifier & Kotlin active)
        let java_svc = IndexDoc {
            path: "/project/src/main/java/com/example/demo/PlainSvc.java".into(),
            text: "package com.example.demo;\n@Service\npublic class PlainSvc { @Autowired OtherRepo repo; }\n".into(),
            symbols: Vec::new(),
        };
        mock.add_file(&java_svc.path, &java_svc.text);
        let edges_default = plugin.index(&java_svc);
        assert!(
            !edges_default
                .markers
                .iter()
                .any(|m| m.key.starts_with("bean-inject#") || m.key.starts_with("bean-def#")),
            "Java plain bean markers must be suppressed when showJavaBeanGutterMarkers is false"
        );
        let java_lang_doc = LangDoc {
            path: java_svc.path.clone(),
            language: "java".into(),
            version: 1,
            text: java_svc.text.clone(),
        };
        assert!(plugin.gutter_actions(&java_lang_doc).is_empty());

        mock.set_setting("showJavaBeanGutterMarkers", "true");
        let edges_enabled = plugin.index(&java_svc);
        assert!(edges_enabled
            .markers
            .iter()
            .any(|m| m.key.starts_with("bean-inject#")));
        assert!(!plugin.gutter_actions(&java_lang_doc).is_empty());

        // 2. Database table schema -> JPA Entity & Repository generation
        let tbl = DatabaseTableRef {
            source_id: "pg-main".into(),
            catalog: None,
            schema: "public".into(),
            table: "customer_orders".into(),
        };
        mock.set_database_table_schema(
            "/project",
            &tbl,
            openidea_plugin::DatabaseTableSchema {
                comment: Some("Orders".into()),
                columns: vec![
                    openidea_plugin::DatabaseColumn {
                        name: "id".into(),
                        data_type: "BIGINT".into(),
                        nullable: false,
                        default_value: None,
                        primary_key: true,
                        comment: None,
                    },
                    openidea_plugin::DatabaseColumn {
                        name: "total_amount".into(),
                        data_type: "DECIMAL(10,2)".into(),
                        nullable: false,
                        default_value: None,
                        primary_key: false,
                        comment: None,
                    },
                ],
                indexes: Vec::new(),
                foreign_keys: Vec::new(),
            },
        );
        let gen_res = plugin
            .run_command("generate-jpa-entity", &inv, Some(&serde_json::to_string(&tbl).unwrap()))
            .unwrap()
            .unwrap();
        assert!(gen_res.contains("CustomerOrders.java"));
        let proj = host::project_of("/project").unwrap();
        let entity_code = proj
            .read_file("src/main/java/com/example/demo/entity/CustomerOrders.java")
            .unwrap();
        assert!(entity_code.contains("@Entity"));
        assert!(entity_code.contains("private BigDecimal totalAmount;"));
        let repo_code = proj
            .read_file("src/main/java/com/example/demo/repository/CustomerOrdersRepository.java")
            .unwrap();
        assert!(repo_code.contains("JpaRepository<CustomerOrders, Long>"));

        // 3. completion_list + RunAnything + CaretMoved + ProjectClosed
        let comp_doc = ProviderDoc {
            path: "/project/src/main/java/com/example/demo/OrderService.java".into(),
            language: "java".into(),
            version: 1,
            text: "@Profile(\"".into(),
        };
        let comp_list = plugin.completion_list(&comp_doc, Position::new(0, 10), None);
        assert!(comp_list.incomplete);

        let suggestions = plugin.suggest("/project", "spring", "spring graph");
        assert!(suggestions.iter().any(|i| i.line.as_deref() == Some("spring graph")));

        plugin.handle_events(
            &[Event::Other {
                kind: "caret-moved".to_owned(),
                data: json!({
                    "path": "/project/src/main/java/com/example/demo/PlainSvc.java",
                    "position": { "line": 2, "character": 15 }
                })
                .to_string(),
            }],
            &inv,
        );
        assert!(mock
            .view_messages()
            .iter()
            .any(|(v, m)| v == "spring" && m.contains(r#""op":"scroll-to-bean""#)));

        plugin.handle_events(
            &[Event::ProjectClosed("/project".to_owned())],
            &inv,
        );
        assert!(!plugin.cache.projects.contains_key("/project"));
    }

    #[test]
    fn providers_ignore_non_spring_yaml_and_properties_before_scan() {
        let _mock = MockHost::install();
        let mut plugin = SpringPlugin::default();

        for (path, lang, text) in [
            (
                "/project/docker-compose.yml",
                "yaml",
                "services:\n  app:\n    image: openjdk:21\n",
            ),
            (
                "/project/gradle.properties",
                "properties",
                "org.gradle.jvmargs=-Xmx2g\n",
            ),
        ] {
            let pdoc = ProviderDoc {
                path: path.into(),
                language: lang.into(),
                version: 1,
                text: text.into(),
            };
            let hdoc = HoverDoc {
                path: path.into(),
                language: lang.into(),
                version: 1,
                text: text.into(),
            };
            let idoc = openidea_plugin::inlay_hints::Document {
                path: path.into(),
                language: lang.into(),
                version: 1,
                text: text.into(),
            };
            let ddoc = DiagnosticsDoc {
                path: path.into(),
                language: lang.into(),
                version: 1,
                text: text.into(),
            };
            let ldoc = LangDoc {
                path: path.into(),
                language: lang.into(),
                version: 1,
                text: text.into(),
            };
            let pos = Position::new(0, 2);
            let range = Range::new(Position::new(0, 0), Position::new(2, 0));

            assert!(plugin.hover(&hdoc, pos).is_none());
            assert!(plugin.inlay_hints(&idoc, range).is_empty());
            assert!(plugin.diagnostics(&ddoc).is_empty());
            assert!(Providers::completion(&mut plugin, &pdoc, pos, None).is_empty());
            let cl = plugin.completion_list(&pdoc, pos, None);
            assert!(cl.items.is_empty());
            assert!(!cl.incomplete);
            assert!(plugin.definition(&pdoc, pos).is_empty());
            assert!(plugin.line_markers(&pdoc).is_empty());
            assert!(plugin.code_actions(&pdoc, range).is_empty());
            assert!(plugin.implementation(&ldoc, pos).is_empty());
            assert!(plugin.document_links(&ldoc).is_empty());
            assert!(plugin.gutter_actions(&ldoc).is_empty());
            assert!(plugin.injections(&ldoc).is_empty());
            assert!(plugin.file_actions(&pdoc, range).is_empty());
        }

        assert!(plugin.cache.projects.is_empty());
    }

    #[test]
    fn snapshot_push_is_gated_by_webview_ready_and_editor_focus_skips_full_scan() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read",
            "editor.read",
            "events",
        ]);
        seed_project(&mock);
        let mut plugin = SpringPlugin::default();
        let inv = mock.invocation();

        // Focusing a Java file must not trigger a full project scan
        let java_path = "/project/src/main/java/com/example/demo/OrderService.java";
        plugin.handle_events(&[Event::EditorFocused(Some(java_path.into()))], &inv);
        assert!(
            plugin
                .cache
                .projects
                .get("/project")
                .is_none_or(|m| !m.scanned),
            "EditorFocused must not trigger scan_project"
        );

        // Saving a file before the WebView is ready must NOT serialize/push a full snapshot
        plugin.handle_events(&[Event::FileSaved(java_path.into())], &inv);
        assert!(
            !mock
                .view_messages()
                .iter()
                .any(|(v, m)| v == "spring" && m.contains(r#""op":"snapshot""#)),
            "should not push snapshot before webview ready"
        );

        // Once WebView sends ready (which scans the project), subsequent FileSaved pushes snapshot
        plugin
            .handle(
                "spring",
                ViewEvent::Message(r#"{"op":"ready"}"#.into()),
                &inv,
            )
            .unwrap();
        assert!(plugin.webview_ready);
        assert!(plugin.cache.projects.get("/project").unwrap().scanned);

        let new_svc = "/project/src/main/java/com/example/demo/ExtraSvc.java";
        mock.add_file(
            new_svc,
            "package com.example.demo;\nimport org.springframework.stereotype.Service;\n@Service public class ExtraSvc {}\n",
        );
        plugin.handle_events(&[Event::FileSaved(new_svc.into())], &inv);
        assert!(
            mock.view_messages()
                .iter()
                .any(|(v, m)| v == "spring" && m.contains(r#""op":"snapshot""#)),
            "should push snapshot on FileSaved after webview is ready"
        );
    }

    #[test]
    fn hover_and_diagnostics_bootstrap_config_without_full_scan() {
        let mock = MockHost::install().with_capabilities(&["project.read", "editor.read"]);
        seed_project(&mock);
        let mut plugin = SpringPlugin::default();

        // A file with @Value("${server.port}") + an unresolved field injection before full scan
        let java_path = "/project/src/main/java/com/example/demo/OrderService.java";
        let java_text = sample_service_java();

        let hover_doc = HoverDoc {
            path: java_path.into(),
            language: "java".into(),
            version: 1,
            text: java_text.into(),
        };
        let _ = plugin.hover(&hover_doc, Position::new(6, 20));

        let model = plugin.cache.projects.get("/project").expect("bootstrapped");
        assert!(model.config_bootstrapped);
        assert!(
            !model.scanned,
            "interactive hover must bootstrap config files without full scan_project"
        );

        // Diagnostics before full scan must NOT emit false-positive SPRING_MISSING_BEAN
        let diag_doc = DiagnosticsDoc {
            path: java_path.into(),
            language: "java".into(),
            version: 1,
            text: java_text.into(),
        };
        let diags = plugin.diagnostics(&diag_doc);
        assert!(
            !diags.iter().any(|d| d.code.as_deref() == Some("SPRING_MISSING_BEAN")),
            "must not report SPRING_MISSING_BEAN before full project scan completes"
        );

        // Config hover still resolves effective properties from bootstrapped application.yml
        let cfg_path = "/project/src/main/resources/application.yml";
        let cfg_text = sample_yaml();
        let cfg_hover = plugin.hover(
            &HoverDoc {
                path: cfg_path.into(),
                language: "yaml".into(),
                version: 1,
                text: cfg_text.into(),
            },
            Position::new(1, 3),
        );
        assert!(cfg_hover.is_some());
    }

    fn sample_customer_orders_schema(mock: &MockHost) -> DatabaseTableRef {
        let tbl = DatabaseTableRef {
            source_id: "pg-main".into(),
            catalog: None,
            schema: "public".into(),
            table: "customer_orders".into(),
        };
        mock.set_database_table_schema(
            "/project",
            &tbl,
            openidea_plugin::DatabaseTableSchema {
                comment: Some("Orders".into()),
                columns: vec![openidea_plugin::DatabaseColumn {
                    name: "id".into(),
                    data_type: "BIGINT".into(),
                    nullable: false,
                    default_value: None,
                    primary_key: true,
                    comment: None,
                }],
                indexes: Vec::new(),
                foreign_keys: Vec::new(),
            },
        );
        tbl
    }

    #[test]
    fn generate_jpa_entity_refuses_existing_entity_without_modifying_files() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read",
            "project.write",
            "database.schema",
            "editor.read",
            "events",
            "storage",
        ]);
        seed_project(&mock);
        let custom_entity =
            "package com.example.demo.entity;\n\npublic class CustomerOrders { public String customMethod() { return \"keep\"; } }\n";
        mock.add_file(
            "/project/src/main/java/com/example/demo/entity/CustomerOrders.java",
            custom_entity,
        );
        let tbl = sample_customer_orders_schema(&mock);

        let mut plugin = SpringPlugin::default();
        plugin.activate(&mock.context("ruyimg.spring")).unwrap();
        let inv = mock.invocation();

        let err = plugin
            .run_command("generate-jpa-entity", &inv, Some(&serde_json::to_string(&tbl).unwrap()))
            .unwrap_err();
        assert!(err.to_string().contains("CustomerOrders.java"), "{err}");

        let proj = host::project_of("/project").unwrap();
        assert_eq!(
            proj.read_file("/project/src/main/java/com/example/demo/entity/CustomerOrders.java")
                .unwrap(),
            custom_entity
        );
        assert!(
            !proj
                .exists("src/main/java/com/example/demo/repository/CustomerOrdersRepository.java")
                .unwrap()
                && !proj
                    .exists("/project/src/main/java/com/example/demo/repository/CustomerOrdersRepository.java")
                    .unwrap()
        );
        let notes = mock.notifications();
        assert!(notes.iter().any(|n| n.level == NotificationLevel::Warning));
        assert!(!notes.iter().any(|n| n.level == NotificationLevel::Info));
    }

    #[test]
    fn generate_jpa_entity_refuses_existing_repository_without_modifying_files() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read",
            "project.write",
            "database.schema",
            "editor.read",
            "events",
            "storage",
        ]);
        seed_project(&mock);
        let custom_repo =
            "package com.example.demo.repository;\n\npublic interface CustomerOrdersRepository { Object findCustom(); }\n";
        mock.add_file(
            "/project/src/main/java/com/example/demo/repository/CustomerOrdersRepository.java",
            custom_repo,
        );
        let tbl = sample_customer_orders_schema(&mock);

        let mut plugin = SpringPlugin::default();
        plugin.activate(&mock.context("ruyimg.spring")).unwrap();
        let inv = mock.invocation();

        let err = plugin
            .run_command("generate-jpa-entity", &inv, Some(&serde_json::to_string(&tbl).unwrap()))
            .unwrap_err();
        assert!(err.to_string().contains("CustomerOrdersRepository.java"), "{err}");

        let proj = host::project_of("/project").unwrap();
        assert_eq!(
            proj.read_file("/project/src/main/java/com/example/demo/repository/CustomerOrdersRepository.java")
                .unwrap(),
            custom_repo
        );
        assert!(
            !proj
                .exists("src/main/java/com/example/demo/entity/CustomerOrders.java")
                .unwrap()
                && !proj
                    .exists("/project/src/main/java/com/example/demo/entity/CustomerOrders.java")
                    .unwrap()
        );
        let notes = mock.notifications();
        assert!(notes.iter().any(|n| n.level == NotificationLevel::Warning));
        assert!(!notes.iter().any(|n| n.level == NotificationLevel::Info));
    }

    #[test]
    fn generate_jpa_entity_opens_preview_when_project_write_denied() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read",
            "database.schema",
            "editor.read",
            "events",
            "storage",
        ]);
        seed_project(&mock);
        let tbl = sample_customer_orders_schema(&mock);

        let mut plugin = SpringPlugin::default();
        plugin.activate(&mock.context("ruyimg.spring")).unwrap();
        let inv = mock.invocation();

        let res = plugin
            .run_command("generate-jpa-entity", &inv, Some(&serde_json::to_string(&tbl).unwrap()))
            .unwrap();
        assert_eq!(res.as_deref(), Some("CustomerOrders"));

        let proj = host::project_of("/project").unwrap();
        assert!(
            !proj
                .exists("src/main/java/com/example/demo/entity/CustomerOrders.java")
                .unwrap()
        );
        assert!(
            !proj
                .exists("src/main/java/com/example/demo/repository/CustomerOrdersRepository.java")
                .unwrap()
        );
        let action_notes = mock.notifications_with_actions();
        assert!(action_notes.iter().any(|a| {
            a.notification.level == NotificationLevel::Warning
                && a.actions.iter().any(|btn| btn.command == "open-permissions")
        }));
    }

    #[test]
    fn generate_jpa_entity_prefers_spring_boot_application_package() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read",
            "project.write",
            "database.schema",
            "editor.read",
            "events",
            "storage",
        ]);
        mock.set_project_root(Some("/project"));
        mock.add_file(
            "/project/src/main/java/com/example/aaa/controller/AlphaController.java",
            "package com.example.aaa.controller;\n\nimport org.springframework.web.bind.annotation.RestController;\n\n@RestController\npublic class AlphaController {}\n",
        );
        mock.add_file(
            "/project/src/main/java/com/example/demo/DemoApplication.java",
            "package com.example.demo;\n\nimport org.springframework.boot.autoconfigure.SpringBootApplication;\n\n@SpringBootApplication\npublic class DemoApplication {}\n",
        );
        let tbl = sample_customer_orders_schema(&mock);

        let mut plugin = SpringPlugin::default();
        plugin.activate(&mock.context("ruyimg.spring")).unwrap();
        let inv = mock.invocation();

        let res = plugin
            .run_command("generate-jpa-entity", &inv, Some(&serde_json::to_string(&tbl).unwrap()))
            .unwrap();
        assert_eq!(
            res.as_deref(),
            Some("src/main/java/com/example/demo/entity/CustomerOrders.java")
        );

        let proj = host::project_of("/project").unwrap();
        assert!(
            proj.exists("src/main/java/com/example/demo/entity/CustomerOrders.java")
                .unwrap()
        );
        assert!(
            proj.exists("src/main/java/com/example/demo/repository/CustomerOrdersRepository.java")
                .unwrap()
        );
        assert!(
            !proj
                .exists("src/main/java/com/example/aaa/controller/entity/CustomerOrders.java")
                .unwrap()
        );
    }

    #[test]
    fn api_0158_actionable_profile_badge_and_console_links_work() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read",
            "editor.read",
            "events",
            "storage",
        ]);
        mock.set_project_root(Some("/project"));
        mock.on_own_command("open-runtime-browser", |_| Ok(None));
        mock.on_own_command("switch-profile", |_| Ok(None));
        let java_src = concat!(
            "package com.example;\n",
            "import org.springframework.context.annotation.Profile;\n",
            "import org.springframework.stereotype.Service;\n",
            "@Service\n",
            "@Profile(\"prod\")\n",
            "public class ProdBillingService {}\n",
        );
        let file = "/project/src/main/java/com/example/ProdBillingService.java";
        mock.add_file(file, java_src);
        mock.open_editor(file, "java", java_src, &[]);

        let mut plugin = SpringPlugin::default();
        plugin.activate(&mock.context("ruyimg.spring")).unwrap();
        assert!(!mock.console_links().is_empty());

        plugin.sync_profile_decorations(file, "java", java_src);
        let decs_map = mock.font_decorations();
        let decs = decs_map
            .get(&("spring-inactive-profile".into(), file.into()))
            .expect("font profile decoration missing");
        assert_eq!(decs[0].actions[0].command, "switch-profile");
        assert_eq!(decs[0].actions[0].argument.as_deref(), Some("prod"));
        assert_eq!(
            decs[0].font.as_ref().and_then(|f| f.style),
            Some(DecorationFontStyle::Italic)
        );

        plugin
            .run_command("switch-profile", &mock.invocation(), Some("prod"))
            .unwrap();
        assert_eq!(mock.view_badges().get("spring").map(String::as_str), Some("prod"));
    }

    #[test]
    fn host_api_version_gates_duplicate_java_event_and_property_features() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read",
            "editor.read",
            "events",
            "storage",
            "run.output",
        ]);
        mock.set_project_root(Some("/project"));

        let pub_java = "/project/src/main/java/com/example/PublisherSvc.java";
        let pub_src = concat!(
            "package com.example;\n",
            "import org.springframework.context.ApplicationEventPublisher;\n",
            "import org.springframework.stereotype.Service;\n",
            "@Service\n",
            "public class PublisherSvc {\n",
            "  private ApplicationEventPublisher publisher;\n",
            "  public void fire() { publisher.publishEvent(new OrderPlacedEvent()); }\n",
            "}\n",
        );
        let lis_java = "/project/src/main/java/com/example/ListenerSvc.java";
        let lis_src = concat!(
            "package com.example;\n",
            "import org.springframework.boot.autoconfigure.condition.ConditionalOnProperty;\n",
            "import org.springframework.context.event.EventListener;\n",
            "import org.springframework.stereotype.Component;\n",
            "@Component\n",
            "@ConditionalOnProperty(name = \"app.notify.enabled\")\n",
            "public class ListenerSvc {\n",
            "  @EventListener\n",
            "  public void onOrder(OrderPlacedEvent ev) {}\n",
            "}\n",
        );
        let kt_lis = "/project/src/main/kotlin/com/example/KtListener.kt";
        let kt_src = concat!(
            "package com.example\n",
            "import org.springframework.boot.autoconfigure.condition.ConditionalOnProperty\n",
            "import org.springframework.context.event.EventListener\n",
            "import org.springframework.stereotype.Component\n",
            "@Component\n",
            "@ConditionalOnProperty(name = \"app.notify.enabled\")\n",
            "class KtListener {\n",
            "  @EventListener\n",
            "  fun onOrder(ev: OrderPlacedEvent) {}\n",
            "}\n",
        );
        let cfg_props_java = "/project/src/main/java/com/example/AppNotifyProps.java";
        let cfg_props_src = concat!(
            "package com.example;\n",
            "import org.springframework.boot.context.properties.ConfigurationProperties;\n",
            "@ConfigurationProperties(prefix = \"app.notify\")\n",
            "public class AppNotifyProps {\n",
            "  private boolean enabled = true;\n",
            "}\n",
        );
        let yml = "/project/src/main/resources/application.yml";
        let yml_src = "app:\n  notify:\n    enabled: true\n";
        mock.add_file(pub_java, pub_src);
        mock.add_file(lis_java, lis_src);
        mock.add_file(kt_lis, kt_src);
        mock.add_file(cfg_props_java, cfg_props_src);
        mock.add_file(yml, yml_src);

        // Legacy OpenIDEA (API 1.21): Java Spring Event markers & Java @ConditionalOnProperty / @ConfigurationProperties nav ARE active
        let mut legacy = SpringPlugin::default();
        let mut legacy_ctx = mock.context("ruyimg.spring");
        legacy_ctx.api_version = "1.21".into();
        legacy.activate(&legacy_ctx).unwrap();

        let _ = legacy.index(&IndexDoc { path: yml.into(), text: yml_src.into(), symbols: vec![] });
        let _ = legacy.index(&IndexDoc { path: cfg_props_java.into(), text: cfg_props_src.into(), symbols: vec![] });
        let pub_edges_legacy = legacy.index(&IndexDoc { path: pub_java.into(), text: pub_src.into(), symbols: vec![] });
        let lis_edges_legacy = legacy.index(&IndexDoc { path: lis_java.into(), text: lis_src.into(), symbols: vec![] });
        assert!(pub_edges_legacy.markers.iter().any(|m| m.key.starts_with("event-listener#")));
        assert!(lis_edges_legacy.markers.iter().any(|m| m.key.starts_with("prop#")));
        let yml_pdoc = ProviderDoc {
            path: yml.into(),
            language: "yaml".into(),
            version: 1,
            text: yml_src.into(),
        };
        let yml_locs_legacy = legacy.definition(&yml_pdoc, Position::new(2, 6));
        assert!(yml_locs_legacy.iter().any(|l| l.path == cfg_props_java));

        // Modern OpenIDEA (API 1.23 / v0.1.60+): Java Event markers & Java property nav suppressed in auto mode,
        // while Kotlin Event markers & Kotlin @Value nav remain active
        let mut modern = SpringPlugin::default();
        let mut modern_ctx = mock.context("ruyimg.spring");
        modern_ctx.api_version = "1.23".into();
        modern.activate(&modern_ctx).unwrap();
        assert!(mock.subscriptions().contains(&EventKind::BuildSynced));
        assert!(mock.subscriptions().contains(&EventKind::JavaClassesRedefined));
        assert!(mock.subscriptions().contains(&EventKind::RunOutput));

        let _ = modern.index(&IndexDoc { path: yml.into(), text: yml_src.into(), symbols: vec![] });
        let _ = modern.index(&IndexDoc { path: cfg_props_java.into(), text: cfg_props_src.into(), symbols: vec![] });
        let pub_edges_modern = modern.index(&IndexDoc { path: pub_java.into(), text: pub_src.into(), symbols: vec![] });
        let lis_edges_modern = modern.index(&IndexDoc { path: lis_java.into(), text: lis_src.into(), symbols: vec![] });
        let kt_edges_modern = modern.index(&IndexDoc { path: kt_lis.into(), text: kt_src.into(), symbols: vec![] });
        assert!(pub_edges_modern.definitions.iter().any(|d| d.key.starts_with("event-pub#")));
        assert!(!pub_edges_modern.markers.iter().any(|m| m.key.starts_with("event-listener#")));
        assert!(!lis_edges_modern.markers.iter().any(|m| m.key.starts_with("prop#")));
        assert!(kt_edges_modern.markers.iter().any(|m| m.key.starts_with("event-pub#")));
        assert!(kt_edges_modern.markers.iter().any(|m| m.key.starts_with("prop#")));
        let yml_locs_modern = modern.definition(&yml_pdoc, Position::new(2, 6));
        assert!(!yml_locs_modern.iter().any(|l| l.path == cfg_props_java));

        // Manual override "alwaysEnable" restores Java overlap features on API 1.23
        mock.set_setting("builtinOverlapMode", r#""alwaysEnable""#);
        let pub_edges_forced = modern.index(&IndexDoc { path: pub_java.into(), text: pub_src.into(), symbols: vec![] });
        let lis_edges_forced = modern.index(&IndexDoc { path: lis_java.into(), text: lis_src.into(), symbols: vec![] });
        assert!(pub_edges_forced.markers.iter().any(|m| m.key.starts_with("event-listener#")));
        assert!(lis_edges_forced.markers.iter().any(|m| m.key.starts_with("prop#")));
        let yml_locs_forced = modern.definition(&yml_pdoc, Position::new(2, 6));
        assert!(yml_locs_forced.iter().any(|l| l.path == cfg_props_java));
        mock.set_setting("builtinOverlapMode", r#""auto""#);

        // RunOutput auto-discovers port & active profiles, BuildSynced / JavaClassesRedefined refresh cleanly
        let inv = mock.invocation();
        modern.handle_events(
            &[
                Event::Other {
                    kind: "run-output".into(),
                    data: "2026-12-14 INFO Tomcat started on port 9095 (http) with context path '/api'\nThe following 1 profile is active: \"prod\"\n".into(),
                },
                Event::Other {
                    kind: "build-synced".into(),
                    data: r#"{"tool":"maven","ok":true}"#.into(),
                },
                Event::Other {
                    kind: "java-classes-redefined".into(),
                    data: r#"{"session":"dbg-1","config":null,"classes":["com.example.PublisherSvc"],"error":null}"#.into(),
                },
            ],
            &inv,
        );
        assert!(modern.discovered_run_urls.iter().any(|u| u == "http://localhost:9095/api/actuator"));
        assert!(modern.discovered_run_profiles.iter().any(|p| p == "prod"));
        assert!(modern.last_hotswap.is_some());

        // WebTab open-in-tab & tab_message roundtrip
        modern.run_command("open-in-tab", &inv, Some("beans")).unwrap();
        assert!(modern.open_web_tabs.contains("spring:beans"));
        modern
            .handle(
                "spring-tab",
                ViewEvent::Other {
                    kind: "tab-message".into(),
                    data: r#"{"key":"spring:beans","text":"{\"op\":\"ready\"}"}"#.into(),
                },
                &inv,
            )
            .unwrap();
        modern
            .handle(
                "spring-tab",
                ViewEvent::Other {
                    kind: "tab-closed".into(),
                    data: r#"{"key":"spring:beans"}"#.into(),
                },
                &inv,
            )
            .unwrap();
        assert!(!modern.open_web_tabs.contains("spring:beans"));
    }

    #[test]
    fn api_124_refreshes_line_markers_and_sets_web_tab_pill_badges() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read",
            "editor.read",
            "storage",
            "events",
        ]);
        mock.set_project_root(Some("/spring-demo"));
        let mut plugin = SpringPlugin::default();
        plugin.activate(&mock.context("ruyimg.spring")).unwrap();
        let inv = mock.invocation();

        // Profile switch + refresh-index + build-synced trigger line marker refreshes.
        plugin.run_command("open-in-tab", &inv, Some("config")).unwrap();
        plugin.run_command("open-in-tab", &inv, Some("runtime")).unwrap();
        plugin.run_command("switch-profile", &inv, Some("prod-east")).unwrap();
        assert_eq!(
            mock.web_tab_badge_texts()
                .get(&("spring-tab".to_owned(), "spring:config".to_owned()))
                .map(String::as_str),
            Some("prod")
        );

        plugin.runtime_instances.push(RuntimeAppInstance {
            id: "inst-1".into(),
            source: "actuator".into(),
            base_url: "http://localhost:8080/actuator".into(),
            app_name: "demo-app".into(),
            pid: None,
            server_port: Some(8080),
            context_path: String::new(),
            active_profiles: vec!["prod-east".into()],
            ready: true,
            health_status: "UP".into(),
            project_root: Some("/spring-demo".into()),
            uptime_ms: None,
            live_beans_json: None,
            mappings_json: None,
            env_json: None,
            conditions_json: None,
            metrics_json: None,
            loggers_json: None,
            health_json: None,
        });
        plugin.update_status_bar(Some("/spring-demo"));
        assert_eq!(
            mock.web_tab_badge_texts()
                .get(&("spring-tab".to_owned(), "spring:runtime".to_owned()))
                .map(String::as_str),
            Some("1")
        );

        plugin.run_command("refresh-index", &inv, None).unwrap();
        plugin.handle_events(
            &[Event::Other {
                kind: "build-synced".into(),
                data: r#"{"tool":"maven","ok":true}"#.into(),
            }],
            &inv,
        );
        assert!(mock.line_marker_refreshes().len() >= 3);
        assert!(
            mock.line_marker_refreshes()
                .iter()
                .all(|(r, p)| r == "/spring-demo" && p.is_none())
        );

        // API 1.24 documentIndexers.filenames indexes Spring metadata and auto-configuration files.
        let manifest = include_str!("../plugin.toml");
        assert!(manifest.contains("spring.factories"));
        assert!(manifest.contains("org.springframework.boot.autoconfigure.AutoConfiguration.imports"));
        assert!(manifest.contains("spring-configuration-metadata.json"));

        // Saving metadata JSON must NOT pollute model.files as YAML and must normalize relaxed `prop#` keys.
        let meta_path = "/spring-demo/src/main/resources/META-INF/spring-configuration-metadata.json";
        let meta_src = r#"{
            "groups":[{"name":"app.custom"}],
            "properties":[{"name":"app.customTimeout","type":"java.lang.Integer","description":"Custom timeout"}]
        }"#;
        mock.add_file(meta_path, meta_src);
        plugin.handle_events(&[Event::FileSaved(meta_path.into())], &inv);
        assert!(
            !plugin
                .cache
                .projects
                .get("/spring-demo")
                .is_some_and(|m| m.files.contains_key(meta_path))
        );
        let meta_edges = plugin.index(&IndexDoc {
            path: meta_path.into(),
            text: meta_src.into(),
            symbols: vec![],
        });
        assert!(meta_edges.definitions.iter().any(|d| d.key == "prop#app.customtimeout"));
        assert!(
            plugin
                .cache
                .projects
                .get("/spring-demo")
                .is_some_and(|m| m.custom_metadata.iter().any(|p| p.name == "app.customTimeout"))
        );

        let imports_path = "/spring-demo/src/main/resources/META-INF/spring/org.springframework.boot.autoconfigure.AutoConfiguration.imports";
        let imports_src = "# comment\ncom.example.demo.CustomAutoConfiguration # inline comment\n";
        let imports_edges = plugin.index(&IndexDoc {
            path: imports_path.into(),
            text: imports_src.into(),
            symbols: vec![],
        });
        assert!(imports_edges.references.iter().any(|r| r.key == "bean-def#CustomAutoConfiguration"));

        // `@AutoConfiguration` classes emit bean-def anchors.
        let autoconfig_edges = plugin.index(&IndexDoc {
            path: "/spring-demo/src/main/java/com/example/demo/CustomAutoConfiguration.java".into(),
            text: "package com.example.demo;\n@AutoConfiguration\npublic class CustomAutoConfiguration {}\n".into(),
            symbols: vec![],
        });
        assert!(autoconfig_edges.definitions.iter().any(|d| d.key == "bean-def#CustomAutoConfiguration"));

        // `spring.factories` supports `:` delimiter and exact cursor ranges across overlapping suffixes.
        let factories_path = "/spring-demo/src/main/resources/META-INF/spring.factories";
        let factories_src = "org.springframework.boot.autoconfigure.EnableAutoConfiguration:\\\n  com.example.BarBaz, com.example.Bar\n";
        let factories_edges = plugin.index(&IndexDoc {
            path: factories_path.into(),
            text: factories_src.into(),
            symbols: vec![],
        });
        let bar_ref = factories_edges.references.iter().find(|r| r.key == "bean-def#Bar").unwrap();
        assert_eq!(bar_ref.range.start.line, 1);
        assert_eq!(bar_ref.range.start.character, 22);

        // Unhandled tabs (e.g. endpoints) do not get runtime badge, and numeric/long-tooltip config profiles stay valid.
        plugin.runtime_instances.push(crate::runtime::RuntimeAppInstance {
            id: "inst-1".into(),
            source: "actuator".into(),
            base_url: "http://127.0.0.1:8080/actuator".into(),
            app_name: "demo".into(),
            pid: Some(100),
            server_port: Some(8080),
            context_path: "/".into(),
            active_profiles: vec![],
            ready: true,
            health_status: "UP".into(),
            project_root: Some("/spring-demo".into()),
            uptime_ms: Some(1000),
            live_beans_json: None,
            mappings_json: None,
            env_json: None,
            conditions_json: None,
            metrics_json: None,
            loggers_json: None,
            health_json: None,
        });
        plugin.open_editor_tab("endpoints", json!({}), Some(&inv));
        assert!(!mock.web_tabs().get(&("spring-tab".into(), "spring:endpoints".into())).unwrap().badge.is_some());

        plugin.open_editor_tab("config", json!({}), Some(&inv));
        plugin.active_profiles.insert("/spring-demo".into(), format!("0_{}", "x".repeat(200)));
        plugin.sync_web_tab_badges(Some("/spring-demo"));
        let web_tabs = mock.web_tabs();
        let config_tab = web_tabs.get(&("spring-tab".into(), "spring:config".into())).unwrap();
        assert!(config_tab.badge.is_some());
        assert!(config_tab.badge_tooltip.as_deref().unwrap().len() <= 128);
    }

    #[test]
    fn api_126_hover_append_augments_bean_value_and_profile_docs() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read",
            "editor.read",
            "code.semantics",
        ]);
        mock.set_project_root(Some("/project"));
        let svc_file = "/project/src/main/java/com/example/BillingService.java";
        let svc_src = concat!(
            "package com.example;\n",
            "import org.springframework.context.annotation.Profile;\n",
            "import org.springframework.stereotype.Service;\n",
            "@Service\n",
            "@Profile(\"prod\")\n",
            "public class BillingService {}\n",
        );
        let props_file = "/project/src/main/resources/application-prod.properties";
        let props_src = "app.billing.currency=USD\n";
        mock.add_file(svc_file, svc_src);
        mock.add_file(props_file, props_src);

        let mut plugin = SpringPlugin::default();
        plugin.activate(&mock.context("ruyimg.spring")).unwrap();
        plugin
            .cache
            .update_file("/project", svc_file, "java", svc_src, Some("prod"));
        plugin
            .cache
            .update_file("/project", props_file, "properties", props_src, Some("prod"));
        plugin.active_profiles.insert("/project".into(), "prod".into());

        let doc = HoverDocumentation {
            language: "java".into(),
            kind: "markdown".into(),
            value: "```java\n@Value(\"${app.billing.currency}\")\n@Profile(\"prod\")\ncom.example.BillingService\n```".into(),
        };
        let appended = plugin
            .append_hover(&doc)
            .expect("expected Spring hover augmentation");
        assert!(appended.contains("app.billing.currency"));
        assert!(appended.contains("USD"));
        assert!(appended.contains("@Profile(prod)"));
        assert!(appended.contains("active"));
        assert!(appended.contains("BillingService"));
        assert!(appended.contains("@Service"));

        let unrelated = HoverDocumentation {
            language: "java".into(),
            kind: "plaintext".into(),
            value: "java.lang.String".into(),
        };
        assert!(plugin.append_hover(&unrelated).is_none());
    }

    #[test]
    fn api_126_inline_completions_suggest_jpa_queries_and_boot_config() {
        let mock = MockHost::install().with_capabilities(&["project.read", "editor.read"]);
        mock.set_project_root(Some("/project"));

        let entity_file = "/project/src/main/java/com/example/User.java";
        let entity_src = concat!(
            "package com.example;\n",
            "import jakarta.persistence.Entity;\n",
            "@Entity\n",
            "public class User {\n",
            "    private Long id;\n",
            "    private String email;\n",
            "    private String username;\n",
            "}\n",
        );
        let repo_file = "/project/src/main/java/com/example/UserRepository.java";
        let repo_src = concat!(
            "package com.example;\n",
            "import org.springframework.data.jpa.repository.JpaRepository;\n",
            "public interface UserRepository extends JpaRepository<User, Long> {\n",
            "    findBy\n",
            "}\n",
        );
        mock.add_file(entity_file, entity_src);
        mock.add_file(repo_file, repo_src);

        let mut plugin = SpringPlugin::default();
        plugin.activate(&mock.context("ruyimg.spring")).unwrap();
        plugin
            .cache
            .update_file("/project", entity_file, "java", entity_src, None);

        let jpa_doc = ProviderDoc {
            path: repo_file.into(),
            language: "java".into(),
            version: 1,
            text: repo_src.into(),
        };
        let jpa_suggestions = plugin.inline_completions(&jpa_doc, Position::new(3, 10));
        assert!(
            jpa_suggestions.len() >= 2,
            "expected multi-variant JPA ghost text, got {jpa_suggestions:?}"
        );
        assert!(
            jpa_suggestions
                .iter()
                .any(|s| s.insert_text.contains("findByEmail(String email)"))
        );
        assert!(
            jpa_suggestions
                .iter()
                .any(|s| s.insert_text.contains("findByUsername(String username)"))
        );

        let props_file = "/project/src/main/resources/application.properties";
        let props_doc = ProviderDoc {
            path: props_file.into(),
            language: "properties".into(),
            version: 1,
            text: "server.po".into(),
        };
        let prop_suggestions = plugin.inline_completions(&props_doc, Position::new(0, 9));
        assert!(
            prop_suggestions
                .iter()
                .any(|s| s.insert_text.starts_with("rt=")),
            "expected server.port ghost text, got {prop_suggestions:?}"
        );
    }

    #[test]
    fn api_126_appearance_aware_font_decorations_and_clear() {
        let mock = MockHost::install().with_capabilities(&["project.read", "editor.read"]);
        mock.set_project_root(Some("/project"));
        let java_src = concat!(
            "package com.example;\n",
            "import org.springframework.context.annotation.Profile;\n",
            "import org.springframework.stereotype.Service;\n",
            "@Service\n",
            "@Profile(\"prod\")\n",
            "public class ProdOnlyService {}\n",
        );
        let file = "/project/src/main/java/com/example/ProdOnlyService.java";
        mock.add_file(file, java_src);

        let mut plugin = SpringPlugin::default();
        plugin.activate(&mock.context("ruyimg.spring")).unwrap();

        // Light theme
        mock.set_appearance(Appearance::Light);
        plugin.sync_profile_decorations(file, "java", java_src);
        let light_decs = mock
            .font_decorations()
            .get(&("spring-inactive-profile".into(), file.into()))
            .cloned()
            .expect("light font decoration missing");
        assert_eq!(
            light_decs[0]
                .colors
                .as_ref()
                .and_then(|c| c.foreground.as_deref()),
            Some("#6b7280")
        );
        assert_eq!(
            light_decs[0].font.as_ref().and_then(|f| f.style),
            Some(DecorationFontStyle::Italic)
        );
        assert_eq!(light_decs[0].actions[0].command, "switch-profile");

        // Dark theme
        mock.set_appearance(Appearance::Dark);
        plugin.sync_profile_decorations(file, "java", java_src);
        let dark_decs = mock
            .font_decorations()
            .get(&("spring-inactive-profile".into(), file.into()))
            .cloned()
            .expect("dark font decoration missing");
        assert_eq!(
            dark_decs[0]
                .colors
                .as_ref()
                .and_then(|c| c.foreground.as_deref()),
            Some("#9ca3af")
        );

        // Activate matching profile -> decorations cleared
        plugin.active_profiles.insert("/project".into(), "prod".into());
        plugin.sync_profile_decorations(file, "java", java_src);
        assert!(
            mock.font_decorations()
                .get(&("spring-inactive-profile".into(), file.into()))
                .is_none_or(Vec::is_empty)
        );
    }

    #[test]
    fn api_126_call_budget_yields_cleanly_and_detached_task_cancels() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read",
            "editor.read",
            "events",
        ]);
        mock.set_project_root(Some("/big-project"));
        let svc_file = "/big-project/src/main/java/com/example/BigSvc.java";
        mock.add_file(
            svc_file,
            "package com.example;\n@Service\npublic class BigSvc {}\n",
        );

        let mut plugin = SpringPlugin::default();
        plugin.activate(&mock.context("ruyimg.spring")).unwrap();

        // Low call budget forces scan_project to yield immediately with scan_partial = true
        mock.set_call_budget(Some(50), 100);
        let proj = host::projects().unwrap().into_iter().next().unwrap();
        let root = plugin.ensure_project_scanned(&proj, true, false);
        assert_eq!(root, "/big-project");
        assert!(plugin.cache.projects[&root].scan_partial);

        let task_id = SpringPlugin::detached_index_task_id(&root);
        assert!(
            plugin.index_tasks.contains_key(&task_id),
            "expected detached index task to be held while scan is partial"
        );

        // Cancelling the detached task via `task-cancelled` releases the handle cleanly
        plugin.handle_events(
            &[Event::Other {
                kind: "task-cancelled".into(),
                data: serde_json::to_string(&task_id).unwrap(),
            }],
            &mock.invocation(),
        );
        assert!(!plugin.index_tasks.contains_key(&task_id));
        assert!(plugin.cancelled_index_tasks.contains(&task_id));

        // With ample budget and force=true, full scan completes and clears scan_partial
        mock.set_call_budget(None, 5000);
        plugin.ensure_project_scanned(&proj, true, false);
        assert!(!plugin.cache.projects[&root].scan_partial);
        assert!(!plugin.index_tasks.contains_key(&task_id));
    }
}
