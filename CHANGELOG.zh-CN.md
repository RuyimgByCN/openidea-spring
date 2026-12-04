## 0.2.0（适配 OpenIDEA API 1.21）

- 升级插件清单与 SDK 至 OpenIDEA API 1.21（`engines.openidea = "^1.21"`）。
- 默认关闭与 IDE 内置重复的 Java Bean 边栏图标及 Services 静态入口列表（可在设置按需开启），与内置 Spring 能力零冲突协同工作。
- 新增数据库表右键 **生成 Spring Data JPA 实体与仓储接口**（基于 `database.schema` 与 `project.write`）。
- 新增 Run Anything（`spring`）、Spring Agent Skill、动态 `completion_list`、光标跟随联动（`caret-moved`）、未激活 `@Profile` 淡化装饰、Services/Run Console 工具栏、**Spring Probe** 探针执行器及防抖文件订阅。
