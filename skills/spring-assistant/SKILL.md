---
name: spring-assistant
description: Inspect Spring Boot profiles, beans, derived JPA repositories, Actuator endpoints, and Spring WebFlux/@HttpExchange routes in this project.
---

# Spring & Spring Boot Assistant Skill

Use the `ruyimg.spring` OpenIDEA plugin commands and searches when helping the user with Spring or Spring Boot code:

- **Run Anything**: Users can invoke `spring profile`, `spring graph`, `spring endpoints`, `spring runtime`, `spring actuator`, or `spring refresh` directly from Run Anything (`Ctrl+Ctrl`).
- **Database -> JPA Generation**: From any table in the Database tool window, use `Generate > Generate Spring Data JPA Entity & Repository` to scaffold a `@Entity` class and `JpaRepository` interface matching columns, primary keys, and foreign keys.
- **Profiles & Effective Config**: Use `Spring: Switch Active Profile` / `Spring: Compare Two Profiles (Diff)` to inspect resolved `application-*.yml` / `.properties` values.
- **Zero-Duplicate Java Beans**: OpenIDEA provides native Java Spring bean gutter navigation; this plugin complements it with interactive dependency graphs, Constructor Injection refactoring, Kotlin/`@Qualifier`/Event/Property links, WebFlux/`@HttpExchange` endpoints, SpEL/Cron validation, and Actuator probing.
