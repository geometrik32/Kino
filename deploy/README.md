# Развёртывание / Deploy

Файлы для запуска **Kino** в Docker (включая TrueNAS / Portainer / Compose-стеки за reverse proxy Traefik).

## Содержимое
- `compose.yaml` — описание стека: база данных PostgreSQL, сервер `kino-server`, Telegram-бот `kino-bot`, `torrserver`, `jackett` и `qbittorrent`;
- `.env.example` — шаблон переменных окружения (скопируйте в `.env` и заполните своими значениями);
- `torrserver/settings.json` — базовые настройки TorrServer для потокового буфера;
- `bot/` — аватарка бота для загрузки в `@BotFather`.

## Важно
- Не добавляйте заполненный `.env` и секреты в репозиторий.
- Держите Jackett и qBittorrent в локальной сети (без прямого доступа из интернета) и смените пароль qBittorrent после первого запуска.

*English:* Docker Compose stack, environment template, TorrServer settings, and bot avatar assets for self-hosting Kino.
