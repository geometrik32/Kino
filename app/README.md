# kino-app

Единое клиентское приложение проекта **Kino** на Dioxus 0.7 для трёх целевых платформ:
- **Web / Telegram Mini App** (`wasm32-unknown-unknown`) — браузерный плеер и интеграция с темами, кнопкой «Назад», вибрацией и безопасными отступами Telegram;
- **Windows Desktop** — нативное окно с встроенным `libmpv` и встроенным автообновлением из релизов GitHub;
- **Android** — нативная обёртка с `ExoPlayer` + FFmpeg-аудиодекодером, полноэкранным режимом и автообновлением из релизов GitHub.

*English:* Multi-platform Dioxus 0.7 client targeting Web/Telegram Mini App, Windows Desktop (`libmpv`), and Android (`ExoPlayer` + FFmpeg).
