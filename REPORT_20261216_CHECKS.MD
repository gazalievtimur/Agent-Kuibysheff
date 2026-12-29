# Отчёт по пункту 2 — сборка и проверки

Выполнен [проект проверки](PLAN_20261216_CHECKS.MD). Сборка и тесты workspace на Windows прошли после повтора тестов вне песочницы запуска. Зафиксированы три отдельные проблемы: переносимость локальной конфигурации, несовместимость с Rust 1.88 при локальном прогоне и отказ обязательной Linux sandbox-проверки в CI.

## Условия

Локально проверено рабочее дерево на базе `0c58a533e6fcf2d8092848c47589d13758016432` с незакоммиченными изменениями, включая `Cargo.toml`, демо-конфигурацию и изменения A2A с тестом `tests/a2a_startup.rs`. ОС — Windows NT 10.0.26300, целевая платформа — `x86_64-pc-windows-msvc`. Основной toolchain — Rust и Cargo 1.97.0, проверка MSRV — Rust 1.88.0, cargo-deny — 0.20.2, Python — 3.12.1. Сборку тестов запустили заново для текущего дерева.

## Локальные результаты

| Команда | Код и результат | Журнал |
| --- | --- | --- |
| `cargo test --workspace --locked --offline --no-run` | 0, тестовые бинарники собраны | [Сборка](target/point2/build.log) |
| `cargo test --workspace --locked --offline` в песочнице запуска | 101, 456 прошли, 3 упали; последующие наборы не запустились | [Тесты в песочнице](target/point2/tests.log) |
| Та же команда вне песочницы запуска | 0, 470 прошли, 0 упали, 1 штатно пропущен | [Полный прогон](target/point2/tests-unrestricted.log) |
| `cargo fmt --all -- --check` | 0 | [Форматирование](target/point2/fmt.log) |
| `cargo clippy --workspace --all-targets --locked --offline -- -D warnings` | 0 | [Clippy](target/point2/clippy.log) |
| `cargo deny check` | 0 вне песочницы. Advisories, bans, licenses и sources прошли с предупреждениями, включая дубли версий. При повторе внутри песочницы код 1 из-за блокировки файла базы advisories | [Ошибка внутри песочницы](target/point2/deny.log) |
| `.\scripts\check-portability.ps1` | 1. Найден локальный абсолютный путь в `.kuibysheff/protected/agents/demo/agent-config.yaml`. При выводе диагностики скрипт также упал на свойстве `Count` для единственного совпадения | [Переносимость](target/point2/portability.log) |
| `python scripts/test_detached_workflows.py` | 0, smoke-тесты прошли | [Detached workflows](target/point2/detached.log) |
| `cargo +1.88 check --workspace --locked --offline` | 101 при повторе вне песочницы. `uuid 1.29.3` требует Rust 1.89.0. Один из запусков внутри песочницы остановился на отказе в доступе к `rustc.exe` | [Повтор MSRV](target/point2/msrv-unrestricted.log), [отказ в доступе](target/point2/msrv.log) |
| `cargo tree --locked --offline -i uuid` | 0. Среди путей к `uuid` — `a2a-client-lf`, `a2a-server-lf`, `a2a-lf` и `agent-client-protocol` | [Дерево зависимостей](target/point2/uuid.log) |

В песочнице запуска три теста `sandbox-windows` упали при создании каталога в ProgramData, установке ACL и создании профиля AppContainer. Все три прошли вне песочницы. В полном прогоне штатно пропущен `python_under_runtime_root_runs`: ему нужен Python в `local/aoc-sandbox-runtime`. Linux namespace-тесты проверялись по CI. Живые LLM-регрессии AoC, SWE-bench, Security и Scale-FS не запускались.

## GitHub Actions

Проверен [прогон CI для указанного SHA](https://github.com/gazalievtimur/Agent-Kuibysheff/actions/runs/48603447106), завершившийся 10 декабря 2026 года. Он покрывает коммит. Локальные изменения вошли только в локальный прогон. [Список заданий CI](target/point2/ci.json).

| Задание | Windows | Linux |
| --- | --- | --- |
| Test (stable) | Успех | Успех |
| Clippy (stable) | Успех | Успех |
| Clippy (1.88) | Успех | Успех |
| MSRV (1.88) | Успех | Успех |
| Offline Python gates, включая переносимость | Успех | Успех |

Общий статус CI — **failure**. В задании Linux sandbox с `REQUIRE_LINUX_SANDBOX=1` namespace-тесты дали 14 успешных результатов и один отказ. В `timeout_kills_process_tree_with_allow_children` после тайм-аута остался файл-маркер `grandchild.alive`. Следующий шаг Agent native-sandbox E2E был пропущен после отказа. [Задание Linux sandbox](https://github.com/gazalievtimur/Agent-Kuibysheff/actions/runs/48603447106/job/149355756172), [журнал отказа](target/point2/linux-sandbox-ci.log).

Исторический CI показывает успешный MSRV для коммита, а локальный запуск Cargo 1.88 воспроизводит несовместимость. Расхождение требует отдельной проверки. Локальная совместимость с Rust 1.88 и прохождение Linux sandbox остаются неподтверждёнными.
