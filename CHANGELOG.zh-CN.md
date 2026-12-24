## 0.5.0（适配 OpenIDEA API 1.26）

- 升级至 OpenIDEA API 1.26（`engines.openidea = "^1.26"`）。
- 新增 `hover-append` 悬停附加卡片，直接在语言服务悬停提示中展示 Spring Bean、`@Value` 与 `@Profile` 摘要。
- 新增多候选 `inline-completion` 行内幽灵补全，支持 Spring Data JPA 派生查询方法与 Spring Boot 配置文件。
- 将未激活 `@Profile` 编辑器装饰升级为自适应主题斜体样式（`set_font_decorations`）。
- 引入 `call_budget` 与 `begin_detached_task` 优化后台项目索引响应性能。

## 0.4.2（适配 OpenIDEA v0.1.61 / API 1.24）

- 基于 OpenIDEA `v0.1.61`（`engines.openidea = "^1.24"`）构建。
- 在全量索引、构建同步与设置变更后调用 `Project::refresh_line_markers(None)` 即时刷新编辑器装订线图标。
- 为 `spring:runtime`、`spring:config`、`spring:beans` 新增 WebTab 状态徽章，并修复运行控制台工具栏对 Spring Boot / JVM 配置的 `when` 条件。
- 通过 `[[contributes.documentIndexers]].filenames` 索引 `spring.factories`、`AutoConfiguration.imports`、`@AutoConfiguration` Bean 与 `spring-configuration-metadata.json`，并支持保存/变更时增量刷新自定义元数据。

## 0.4.1（适配 OpenIDEA v0.1.60 / API 1.23）

- 将「Bean 与依赖图」布局重构为全高 Flex 布局，切换到 **依赖图** 模式时画布自动铺满整个视图高度。
- 在 **分栏** 模式下新增上下与左右可拖拽分割条，支持实时调节分块大小与双击复位（窄屏自动堆叠）。
- 优化依赖图画布交互：改用 `setPointerCapture` 平移、阻止节点与工具栏控件冒泡误触，并新增鼠标滚轮缩放。

## 0.4.0（适配 OpenIDEA v0.1.60 / API 1.23）

- 升级至 OpenIDEA `v0.1.60`（`engines.openidea = "^1.23"`），新增基于宿主 API 版本的 Java 功能去重开关（`HostFeatureGates`），在提供对应内置能力的版本自动避让并在旧版本中自动开启。
- 新增编辑器标签页 `spring-tab`（`open-in-tab` 命令），与侧边栏视图协同工作。
- 新增可选 `code.semantics` 外部类型签名悬停增强与 `run.output` 运行日志端口/Profile/Actuator 地址自动发现。
- 接入光标附近选择列表 `host::pick_at`（含 `host::pick` 降级回退）、`build-synced`（失败同步跳过重扫）与 `java-classes-redefined` 事件刷新，并适配 `#9865` 控件主题令牌。

## 0.3.0（适配 OpenIDEA v0.1.58 / API 1.21）

- 升级至 OpenIDEA `v0.1.58`（`engines.openidea = "^1.21"`），恢复底部状态栏图标样式、`runConsole.toolbar` 控制台工具栏与 API 1.21 分段设置控件。
- 将未激活 `@Profile` 编辑器行内装饰升级为 `host::set_actionable_decorations`，悬浮卡片新增一键切换 Profile 按钮。
- 新增控制台本机 URL 可点击链接（`host::set_console_links`）直达浏览器预览，并支持视图角标实时展示当前 Profile（`host::set_view_badge`）。
- 完整保留 `0.2.3` JPA 实体/仓储防覆盖保护及 `0.2.1` 10 万级文件工作区性能优化。

## 0.2.3（适配 OpenIDEA API 1.20）

- 修复 `generate-jpa-entity`（生成 Spring Data JPA 实体与仓储接口）在写入前未校验冲突的问题：先同时检查实体与仓储目标路径，若任一文件已存在则拒绝覆盖并保持原文件完整、在只读预览标签页展示生成代码；若第二步写入失败则明确报错而不误报成功。
- 新增公共命令入口回归测试，覆盖已有实体文件保留、已有仓储文件保留及 `project.write` 拒绝时的只读预览降级。
- 在 `README.md` 中补充 `project.write`（高风险）与 `database.schema` 权限的触发入口、目标路径、冲突处理及无权限降级说明。

## 0.2.2（适配 OpenIDEA API 1.20）

- 基于已发布的 OpenIDEA `v0.1.57`（`engines.openidea = "^1.20"`）重新编译并签名打包以适配插件市场，完整保留 `0.2.1` 的稳定性修复与大规模工作区性能优化。

## 0.2.1（适配 OpenIDEA API 1.21）

- 修复打开非 Spring 的 YAML、`.properties` 或未命名文件时 `ProjectCache::model_for_doc` 触发 `expect("inserted above")` panic 并导致并发导航索引失败的问题。
- 新增面向 10 万文件工作区的两级索引机制：编辑器 Provider 仅执行轻量配置文件引导，避免同步全量扫描超时；打开面板或全量命令时利用宿主原生多线程 `project.search_text`、合并花括号 glob、后台任务 Fuel 自动续充及 12 秒扫描时间预算完成索引。
- 将 Java/Kotlin 预过滤重写为单遍 `@` 注解扫描，直接跳过 `pom.xml`/`logback*`/`*Mapper.xml` 等非 Spring XML，裁剪空 POJO 缓存并限制 `file_hashes` 上限，新增 Bean 依赖图结构化脏检查、迭代式 DFS 环检测、版本号缓存 `MetadataIndex`/`EffectiveProperties`、O(1) 实体索引校验及 `webview_ready` 快照门控。
- 优化 WebView 前端性能：大图自动切换至 80 节点焦点局部依赖图、SVG 平移缩放与节点渲染隔离、`useDeferredValue` 防抖筛选以及全标签页分页加载。

## 0.2.0（适配 OpenIDEA API 1.21）

- 升级插件清单与 SDK 至 OpenIDEA API 1.21（`engines.openidea = "^1.21"`）。
- 默认关闭与 IDE 内置重复的 Java Bean 边栏图标及 Services 静态入口列表（可在设置按需开启），与内置 Spring 能力零冲突协同工作。
- 新增数据库表右键 **生成 Spring Data JPA 实体与仓储接口**（基于 `database.schema` 与 `project.write`）。
- 新增 Run Anything（`spring`）、Spring Agent Skill、动态 `completion_list`、光标跟随联动（`caret-moved`）、未激活 `@Profile` 淡化装饰、Services/Run Console 工具栏、**Spring Probe** 探针执行器及防抖文件订阅。
