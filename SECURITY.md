# Политика безопасности / Security Policy

## Как сообщить об уязвимости

Если вы обнаружили проблему безопасности в **Kino («Орловский кинопоказ»)**, пожалуйста, **не публикуйте её в открытых Issues**.

Вместо этого воспользуйтесь приватным сообщением об уязвимости на GitHub (**Security → Report a vulnerability** в этом репозитории), если функция включена, либо свяжитесь с владельцем репозитория напрямую через профиль GitHub (`geometrik32`).

Укажите в сообщении:
- затронутый компонент (сервер, Telegram-бот, веб/Mini App, Windows или Android);
- описание проблемы и сценарий воспроизведения;
- при наличии — оценку возможного влияния.

## Рекомендации для самостоятельного развёртывания

- Не храните `.env`, ключи API, токены Telegram-бота, сертификаты подписи Android и пароли в git.
- Не открывайте Jackett и qBittorrent наружу в интернет — держите их в локальной сети или за авторизацией.
- Используйте HTTPS (например, через reverse proxy Traefik) и уникальные значения секретов в `deploy/.env`.

---

*English summary:* Please do not report security vulnerabilities in public issues. Use GitHub's private vulnerability reporting or contact the maintainer (`geometrik32`) directly, and never commit `.env` files, API keys, bot tokens, or signing keys.
