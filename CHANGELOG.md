## 0.5.0 (OpenIDEA API 1.26)

- Upgraded to OpenIDEA API 1.26 (`engines.openidea = "^1.26"`).
- Added `hover-append` Spring Bean, `@Value`, and `@Profile` summaries appended directly to language server hover popups.
- Added multi-variant `inline-completion` ghost text suggestions for Spring Data JPA derived queries and Spring Boot configuration files.
- Upgraded inactive `@Profile` editor decorations to theme-aware italic `set_font_decorations`.
- Adopted `call_budget` and `begin_detached_task` for responsive background project indexing.

## 0.4.3 (OpenIDEA v0.1.61 / API 1.24)

- Assigned distinct OpenIDEA built-in icons (`refresh`, `open-in-tool-window`, `web`, `eyedropper`) to the `services.toolbar` and `runConsole.toolbar` commands so toolbar buttons no longer repeat the plugin icon.

## 0.4.2 (OpenIDEA v0.1.61 / API 1.24)

- Built against OpenIDEA `v0.1.61` (`engines.openidea = "^1.24"`).
- Refreshes open editor line markers immediately via `Project::refresh_line_markers(None)` on index, build sync, and settings changes.
- Added live WebTab pill badges for `spring:runtime`, `spring:config`, and `spring:beans`, and fixed `runConsole.toolbar` `when` conditions for Spring Boot / JVM run configurations.
- Indexes `spring.factories`, `AutoConfiguration.imports`, `@AutoConfiguration` bean classes, and `spring-configuration-metadata.json` / `additional-spring-configuration-metadata.json` via `[[contributes.documentIndexers]].filenames` with incremental `FileSaved`/`FilesChanged` updates.

## 0.4.1 (OpenIDEA v0.1.60 / API 1.23)

- Updated `BeansTab` layout to full-height flex so **Dependency Graph** mode expands to fill the entire viewport height.
- Added draggable vertical and horizontal splitters in **Split** mode (with double-click reset to default ratios and vertical stacking on narrow screens).
- Improved dependency graph interaction with `setPointerCapture` panning, bubble-safe node/toolbar controls, and mouse-wheel zoom.

## 0.4.0 (OpenIDEA v0.1.60 / API 1.23)

- Upgraded to OpenIDEA `v0.1.60` (`engines.openidea = "^1.23"`) with version-gated Java feature deduplication (`HostFeatureGates`) so Java property navigation and bean markers automatically yield on `>= 1.23` while remaining active on older hosts.
- Added `spring-tab` Editor WebTab (`open-in-tab`) alongside the sidebar panel.
- Added optional `code.semantics` hover enrichment for external JAR/Spring types and `run.output` auto-discovery of active ports, profiles, and Actuator URLs.
- Upgraded quick pickers to `host::pick_at` near the caret with `host::pick` fallback, subscribed to `build-synced` (skipping failed syncs) / `java-classes-redefined`, and aligned WebView styles with `#9865` control theme tokens.

## 0.3.0 (OpenIDEA v0.1.58 / API 1.21)

- Upgraded to OpenIDEA `v0.1.58` (`engines.openidea = "^1.21"`), restoring icon-only status bar, `runConsole.toolbar` quick actions, and API 1.21 segmented Settings controls.
- Upgraded inactive `@Profile` editor decorations to `host::set_actionable_decorations` with a one-click **Switch Profile** button in hover cards.
- Added clickable local Spring URL console links (`host::set_console_links`) opening directly in browser, plus active profile view stripe badge (`host::set_view_badge`).
- Preserves all `0.2.3` JPA collision-safety fixes and `0.2.1` large-workspace two-tier indexing optimizations.

## 0.2.3 (OpenIDEA API 1.20)

- Fixed `generate-jpa-entity` (`Generate Spring Data JPA Entity & Repository`) to check both target paths (`entity` and `repository`) before writing, refusing overwrites onto existing user source files and opening a read-only preview tab instead, and explicitly reporting second-file write failures instead of claiming success.
- Added public-entry regression tests for existing entity preservation, existing repository preservation, and denied `project.write` read-only preview fallback.
- Documented `project.write` (High risk) and `database.schema` usage, trigger, target paths, collision handling, and permission-denied behavior in `README.md`.

## 0.2.2 (OpenIDEA API 1.20)

- Rebuilt and re-signed against released OpenIDEA `v0.1.57` (`engines.openidea = "^1.20"`) for marketplace compatibility while retaining all `0.2.1` stability fixes and large-workspace optimizations.

## 0.2.1 (OpenIDEA API 1.21)

- Fixed `ProjectCache::model_for_doc` / `model_for_doc_with_graph` panic (`expect("inserted above")`) on non-Spring YAML, `.properties`, and untitled documents that crashed the plugin and interrupted concurrent navigation indexing.
- Added two-tier indexing for 100,000+ file workspaces: instant config-only bootstrap for editor providers (preventing synchronous scan timeouts) and native multi-threaded `project.search_text` discovery, single-call brace globs, background task fuel refills, and a 12s scan budget for full scans.
- Rewrote the Java/Kotlin prefilter as a single-pass `@`-annotation scanner, skipped non-Spring XML (`pom.xml`, `logback*`, `*Mapper.xml`), pruned empty POJO `FileFacts` with bounded `file_hashes`, added structural bean-graph dirty checking, iterative DFS cycle detection, cached `MetadataIndex`/`EffectiveProperties`, O(1) indexed JPA entity validation, and `webview_ready` snapshot gating.
- Optimized the WebView UI with 80-node focused dependency graph subsetting, memoized SVG pan/zoom, `useDeferredValue` filtering, and paginated lists across all tabs.

## 0.2.0 (OpenIDEA API 1.21)

- Upgraded manifest and SDK to OpenIDEA API 1.21 (`engines.openidea = "^1.21"`).
- Eliminated duplicate Java Bean gutter markers (`showJavaBeanGutterMarkers = false`) and offline static Boot Services nodes (`showStaticBootAppsInServices = false`) alongside OpenIDEA's built-in Spring features.
- Added **Generate Spring Data JPA Entity & Repository** in Database Table context menus (`database.schema` + `project.write`).
- Added `RunAnything` (`spring`), Spring Assistant agent skill (`[[contributes.skills]]`), incomplete `completion_list`, `caret-moved` Autoscroll from Source, styled decorations for inactive `@Profile`, Services/Run Console toolbars, `Spring Probe` javaAgent executor, and debounced file subscriptions.
