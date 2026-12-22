<p align="center">
  <img src="deploy/bot/avatar.svg" alt="Kino — Орловский кинопоказ" width="120" height="120" />
</p>

<h1 align="center">Kino («Орловский кинопоказ»)</h1>

<p align="center">
  Свой домашний кинотеатр: каталог фильмов и сериалов, потоковый просмотр прямо из торрентов<br />
  и <strong>продолжение с того же места на любом устройстве</strong> — та же раздача, та же серия, та же секунда.
</p>

<p align="center">
  <strong>Self-hosted streaming home theater built in Rust (Axum, Dioxus, PostgreSQL, Telegram Bot, TorrServer, Jackett, qBittorrent, ffmpeg, libmpv, ExoPlayer).</strong><br />
  Watch movies and series directly from torrents with cross-device playback sync, Watch Together, Telegram Mini App, Web, Windows, and Android clients.
</p>

---

## Зачем создан проект / Why Kino?

Многие домашние медиасерверы требуют заранее скачивать фильмы вручную, путаются в раздачах и не сохраняют единый прогресс между телефоном, браузером и компьютером.

**Kino** объединяет всё в одном личном кинотеатре:
- не нужно ждать полной загрузки — воспроизведение идёт потоком прямо из торрентов (а при желании любой фильм или сезон можно скачать заранее на сервер);
- прогресс, выбранная раздача, серия, звуковая дорожка и секунда синхронизируются между всеми устройствами;
- удобный вход через Telegram без паролей и закрытый доступ только по приглашениям для семьи и друзей.

---

## Основные возможности

- **Каталог фильмов и сериалов (TMDB):** поиск и подборки на русском языке (при отсутствии `TMDB_API_KEY` работает встроенный демо-каталог), персональные полки по вашим оценкам и истории, актёрский состав и фильмография, рекомендации и похожие тайтлы.
- **Поиск и умный выбор раздач:** опрос трекеров через Jackett и дополнительные источники Torznab, автоматическое определение качества, кодека, HDR/Dolby Vision, озвучки, субтитров и серий, фильтрация по языку и битрейту, автоподбор качества отдельно для ПК и телефона.
- **Плавный просмотр на любом устройстве:**
  - **Web / Telegram Mini App:** браузерный плеер с автоматической серверной адаптацией неподдерживаемых форматов (ffmpeg с поддержкой аппаратного ускорения Intel Quick Sync / VA-API) и SSD-кешем паузы для быстрого возврата.
  - **Windows Desktop:** нативный плеер на базе `libmpv` без серверного перекодирования.
  - **Android:** нативный плеер на базе `ExoPlayer` + FFmpeg-аудиодекодера без серверного перекодирования.
- **Совместный просмотр и синхронизация:** общая комната на главной странице, синхронные воспроизведение, пауза и перемотка, перенос вывода звука между своими устройствами, автоматический учёт прогресса отдельно для каждого участника.
- **Комфорт при просмотре сериалов:** пропуск заставок, повторов и титров (по базам IntroDB / AniSkip и анализу глав/аудио для скачанных сезонов), переход к следующей серии с фоновым прогревом, запоминание дорожки, субтитров и масштаба кадра.
- **Личная библиотека и соцфункции:** списки статусов («Смотрю», «Жду следующей серии», «Просмотрено», «Хочу посмотреть», «Жду», «Брошено»), оценки 1–5★ для тайтла, сезона и серии, пересмотры со счётчиком, календарь новых серий и премьер, просмотр библиотек участников.
- **Предзагрузка на диск (qBittorrent):** кнопка «Скачать заранее» с отображением прогресса, уведомлением в Telegram и плеере по готовности и автоматической очисткой после просмотра.
- **Telegram-бот и Mini App:** вход без пароля, поиск, случайный фильм, «Продолжить просмотр», дайджест трендов, уведомления о новых сериях, релизах и готовых загрузках, приглашения для новых участников.
- **Автообновление приложений:** клиенты для Windows и Android проверяют новые сборки в релизах GitHub и обновляются с проверкой целостности.

---

## Поддерживаемые платформы

| Платформа | Клиент | Воспроизведение |
| --- | --- | --- |
| **Web (браузер)** | Dioxus (WASM) | `<video>` + адаптация `ffmpeg` на сервере при необходимости |
| **Telegram Mini App** | Dioxus (WASM) | Интеграция с темой, безопасными отступами, кнопкой «Назад», вибрацией и полноэкранным плеером |
| **Windows (Desktop)** | Dioxus Desktop + `libmpv` | Прямое воспроизведение `HEVC`, `AV1`, `HDR`, `MKV`, `AC3`/`DTS` без нагрузки на сервер |
| **Android (Mobile)** | Dioxus Mobile + `ExoPlayer` | Прямое воспроизведение с аппаратным видеодекодером и FFmpeg-звуком |

---

## Архитектура проекта

Репозиторий организован как Rust workspace (7 крейтов):

| Папка | Описание |
| --- | --- |
| [`crates/core`](crates/core/README.md) | Общие типы данных API, каталога, прогресса, раздач и настроек |
| [`crates/server`](crates/server/README.md) | Backend API на Axum + PostgreSQL, авторизация, TMDB, Jackett, TorrServer, ffmpeg, qBittorrent, синхронизация |
| [`crates/bot`](crates/bot/README.md) | Telegram-бот на Teloxide: поиск, списки, вход на сайт, тренды, приглашения и уведомления |
| [`crates/ui`](crates/ui/README.md) | Общий интерфейс экранов и плеера на Dioxus 0.7 |
| [`crates/mpv`](crates/mpv/README.md) | Обёртка над `libmpv` для нативного воспроизведения на Windows |
| [`crates/preview`](crates/preview/README.md) | Генератор статического HTML на демо-данных для проверки вёрстки без сборки WASM |
| [`app`](app/README.md) | Общий клиент для Web/Mini App, Windows и Android |
| [`deploy`](deploy/README.md) | Конфигурация Docker Compose, пример `.env`, настройки TorrServer и ресурсы бота |
| [`docs`](docs/README.md) | Живая спецификация проекта и журнал задач |

---

## Команды Telegram-бота

| Команда | Что делает |
| --- | --- |
| `/start` | Открыть кинотеатр, принять приглашение или подтвердить вход на сайт |
| `/search <название>` | Найти фильм или сериал (можно просто написать название в личном чате) |
| `/random` | Подобрать случайный фильм (по жанру, длительности и рейтингу) |
| `/continue` | «Продолжить просмотр» с запуском нужной серии и позиции |
| `/my` | Просмотр личных списков и статусов |
| `/trending` | Дайджест «Сегодня в тренде» |
| `/login` | Одноразовая ссылка (10 минут) для входа на сайт или в приложение |
| `/help` | Справка по командам |
| `/invite` | Создать приглашение (только для администраторов) |

При запуске бот автоматически настраивает описание, меню команд и кнопку открытия Mini App. Аватарку (`deploy/bot/avatar.png`) можно загрузить вручную через `@BotFather` → `/setuserpic`.

---

## Быстрый старт (разработка)

Требуются Rust (stable) и PostgreSQL.

```sh
# Проверка и тесты (для части тестов нужна база данных DATABASE_URL)
cargo test --workspace --locked

# Запуск сервера (переменные окружения описаны в deploy/.env.example)
cargo run -p kino-server

# Генерация предпросмотра всех экранов на демо-данных
cargo run -p kino-preview -- preview/
```

Для сборки веб-интерфейса нужен [Dioxus CLI](https://dioxuslabs.com/) 0.7:

```sh
rustup target add wasm32-unknown-unknown
cd app && dx serve                # режим разработки
cd app && dx bundle --web --release
```

Для сборки Android-приложения:

```sh
rustup target add aarch64-linux-android
# требуются Android SDK (android-34) и NDK 27: ANDROID_HOME, ANDROID_NDK_HOME
cd app && dx bundle --android --release --features mobile --no-default-features
```

Сборки для **Docker**, **Windows** и **Android** также автоматизированы через GitHub Actions (`.github/workflows/`).

---

## Установка на свой сервер (Docker / TrueNAS)

1. Скопируйте содержимое [`deploy/`](deploy/README.md) на сервер и переименуйте `.env.example` в `.env`, заполнив свои ключи и домен.
2. В `@BotFather` привяжите свой домен командой `/setdomain`.
3. Запустите стек: `docker compose up -d`.
4. Настройте трекеры в Jackett (доступен локально) и смените стандартный пароль qBittorrent.
5. Подробнее об окружении, компонентах и безопасности — в [`deploy/README.md`](deploy/README.md) и [`SECURITY.md`](SECURITY.md).

---

## Документация, вклад и лицензия

- Подробная спецификация проекта: [`docs/PROJECT.md`](docs/PROJECT.md)
- Как сообщить об ошибке или предложить изменения: [`CONTRIBUTING.md`](CONTRIBUTING.md)
- Политика безопасности: [`SECURITY.md`](SECURITY.md)
- Лицензия: [MIT](LICENSE)

---

## English Overview

**Kino** is a self-hosted home theater written in Rust that lets a private group of invited users browse movies and TV shows via TMDB, stream directly from torrents without waiting for full downloads, and seamlessly continue playback across devices (Web, Telegram Mini App, Windows Desktop, and Android). It combines an Axum + PostgreSQL backend, a Dioxus 0.7 multi-platform UI, a Teloxide Telegram bot, Jackett/Torznab search, TorrServer streaming, qBittorrent preloading, hardware-accelerated ffmpeg transcoding with SSD pause caching, intro/credits skipping, Watch Together rooms, and native `libmpv` / `ExoPlayer` playback. Licensed under MIT.
