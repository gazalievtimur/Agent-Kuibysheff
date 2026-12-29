# Совместимость uuid с Rust 1.88

Дата: 18 декабря 2026 года. Изменения выполнены в текущем рабочем дереве поверх `c6781eae3ac9cf44f283ef5d1dcb59ae4040d481`, с сохранением предшествующих изменений.

## Причина и исправление

В `Cargo.lock` находился `uuid 1.29.3`, требующий Rust 1.89. Последний совместимый выпуск в доступном индексе — `1.26.1`, с `rust-version = "1.85.0"`; начиная с `1.27.0` требуется 1.89. Минимальный Rust проекта остаётся 1.88.

Выполнено `cargo update -p uuid --precise 1.26.1 --offline`. Все потребители (A2A-клиент, сервер и типы, ACP) используют одну версию `uuid 1.26.1`. Cargo также переключил ребро `tempfile -> getrandom` с уже присутствующей версии 0.4.3 на уже присутствующую 0.3.4; версии остальных пакетов не изменились.

В `.cargo/config.toml` добавлено:

```toml
[resolver]
incompatible-rust-versions = "fallback"
```

Настройка предпочитает зависимости, совместимые с объявленным `rust-version`, при разрешении версий. Она не является строгим запретом несовместимых зависимостей: при отсутствии совместимого кандидата решение всё ещё требует проверки MSRV. Существующий CI с `--locked` и Rust 1.88 остаётся обязательной проверкой.

`cargo update -p uuid --offline --dry-run` подтвердил: `Locking 0 packages to latest Rust 1.88 compatible versions`. Прямую зависимость от `uuid` в приложение не добавляли. В changelog добавлено исправление совместимости.

## Проверки

- `cargo +1.88 check --workspace --locked --offline`: код 0, весь workspace проверен на Rust 1.88; журнал `local/uuid-msrv.log`. Запущено вне песочницы, где доступен этот toolchain.
- `cargo test --workspace --locked --offline`: код 0, 477 тестов прошли, 0 упали, 1 ignored; журнал `local/uuid-tests.log`. Прогон вне песочницы включает Windows ACL и AppContainer. Пропущен `python_under_runtime_root_runs`, требующий локального Python runtime.
- `cargo deny check`: код 0, `advisories ok, bans ok, licenses ok, sources ok`; журнал `local/uuid-deny.log`. Проверка повторена вне песочницы из-за запрета записи lock-файла базы advisory. Предупреждения о дереве зависимостей не блокируют проверку.
- `cargo fmt --all -- --check` и `git diff --check`: прошли.

Исходники `uuid 1.26.1` скачаны через `cargo fetch --locked`, поскольку их не было в локальном кеше. Журнал: `local/uuid-fetch.log`. Linux и CI нового дерева не запускались; коммит и публикация не выполнялись.
