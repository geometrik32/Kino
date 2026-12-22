# Участие в проекте / Contributing

Спасибо за интерес к проекту **Kino («Орловский кинопоказ»)**!

## Как сообщить об ошибке или предложить идею

- Откройте Issue в этом репозитории.
- Опишите, на какой платформе возникла проблема (Web, Telegram Mini App, Windows или Android), шаги для воспроизведения и ожидаемый результат.
- Прикладывайте скриншоты или фрагменты логов, предварительно убрав токены, ключи API и личные данные.

## Как предложить изменения (Pull Request)

1. Сделайте форк репозитория и создайте ветку от `main`.
2. Старайтесь делать небольшие, тематические коммиты.
3. Перед отправкой изменений выполните проверки из корня репозитория:
   ```sh
   cargo fmt --all --check
   cargo clippy --workspace --all-targets --locked -- -D warnings
   cargo clippy -p kino-app --target wasm32-unknown-unknown --locked -- -D warnings
   cargo test --workspace --locked
   ```
   (Для части серверных тестов требуется PostgreSQL и переменная `DATABASE_URL`.)
4. Подробная спецификация архитектуры и поведения экранов находится в [`docs/PROJECT.md`](docs/PROJECT.md).

---

*English summary:* Bug reports and feature proposals are welcome via GitHub Issues. For pull requests, please branch from `main`, keep changes focused, strip secrets from logs, and pass `cargo fmt`, `cargo clippy` (native and `wasm32-unknown-unknown`), and `cargo test`.
