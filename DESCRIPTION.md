# Spring & Spring Boot for OpenIDEA

IntelliJ IDEA-aligned Spring & Spring Boot suite designed to complement (never duplicate) OpenIDEA's built-in Spring features:

- **Beans & DI Index**: Interactive Bean Dependency Graph, circular dependency detection, constructor-injection refactoring, Kotlin/@Qualifier/Spring Event navigation
- **Boot Config & Profiles**: `application.yml` / `.properties` completion, profile switching, effective config diff, YAML ↔ Properties AST conversion, inactive `@Profile` dimming
- **Web & Endpoints**: WebFlux functional router & `@HttpExchange` indexing, cURL generation, `@PathVariable` checks
- **Data JPA, SpEL & Cron**: Database Table → JPA `@Entity` + `JpaRepository` generator, derived query validation/completion, `@Query` SQL injection, 6-field Cron explainer
- **Runtime & Services**: Actuator monitor, named **Spring Probe** javaAgent executor, Run Console highlighting, Services toolbar, Datasource sync, and Run Anything (`spring`)
