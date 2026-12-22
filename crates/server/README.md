# kino-server

HTTP API сервер проекта **Kino** на Rust (`axum` + `sqlx` + PostgreSQL).

## Основные задачи
- авторизация через Telegram (автоматическая в Mini App и по одноразовой ссылке для сайта/приложений), доступ по приглашениям, кеширование аватаров;
- проксирование каталога и постеров TMDB с русскоязычной локализацией, персонализацией подборок и демо-каталогом без ключа;
- параллельный поиск и фильтрация раздач через Jackett и дополнительные Torznab-источники;
- потоковый просмотр через TorrServer и с диска (qBittorrent), анализ дорожек и субтитров через `ffprobe`, перекодирование через `ffmpeg` (включая Intel QSV / VA-API) и SSD-кеш паузы;
- пропуск заставок, повторов и титров (IntroDB, AniSkip и анализ скачанных серий);
- живая синхронизация просмотра и совместные комнаты (WebSocket);
- фоновые задачи, уведомления, миграции базы данных и раздача собранного веб-интерфейса.

*English:* Axum + PostgreSQL backend handling Telegram auth, TMDB catalog proxy, Jackett/Torznab search, TorrServer streaming, qBittorrent preloading, ffmpeg transcoding, pause caching, segment skipping, and Watch Together sync.
