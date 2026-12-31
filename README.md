# SiaDeskService

**Системная служба удалённого доступа SiaDesk для Windows.** Rust-бинарник, который реально захватывает рабочий стол, отдаёт экран и принимает ввод, предоставляет HTTP/WebSocket API на порту **48803**, хранит активный JSON-паспорт буфера и ретранслирует чанки этапа 2. Управляется пультом `SiaDeskServer`, а смотрит/копирует через него `SiaDeskClient`.

- Сайт: [siaplc.ru](https://siaplc.ru) · Store: [SiaDeskService](https://siaplc.ru/programs/SiaDeskService) · Исходники: [SiaGlobe-dev/SiaDeskService](https://github.com/SiaGlobe-dev/SiaDeskService)
- Лицензия: **MIT**, автор **Elena Me / SiaGlobe**, 2026. Стек: Rust, tokio/axum, Windows x64; в публичном комплекте один `SiaDeskService.exe`.
- Служба Windows `SiaDeskService` работает как **LocalSystem**: host-процесс в session 0, worker — в интерактивной session 1, чтобы видеть ввод/экран пользователя. Публичный exe — самостоятельная служба, устанавливаемая с правами администратора; обычный запуск из пользовательской сессии используется для отладки/проверки.

## 1. Кто за что отвечает

| Программа | Ответственность |
|---|---|
| **SiaDeskService** (этот репозиторий) | Захват экрана, тайловый поток, JPEG/PNG-кадр, WebSocket мыши/клавиатуры, Windows clipboard-host, один слот паспорта и сессии передачи этапа 2. |
| **SiaDeskServer** | Пульт управления службой на том же ПК: состояние, настройки, сеть/брандмауэр, доступ, журнал, GUI-агент буфера. |
| **SiaDeskClient** | Удалённый клиент: просмотр экрана, ввод, отправка/приём паспортов, инспектор, внешняя плашка приёма. |

## 2. Запуск и режимы

`SiaDeskService.exe` — основной режим локального сервера в текущей сессии. Служебные аргументы: `--service` (точка входа Windows-службы), `--worker` (рабочий процесс в пользовательской сессии), `--install-service`, `--uninstall-service`. При запуске из обычной сессии `main.rs` проверяет `startup_allowed`: если установлена Windows-служба `SiaDeskService`, управление передаётся ей; иначе поднимается локальный сервер. SiaPublish запускает exe как обычный процесс, а системный хост сам поднимает worker.

- Порт по умолчанию **48803** (`config.json`, bind/high). API — axum HTTP + WebSocket `/tiles`, `/ws`; аутентификация клиента — логин/пароль/токен сессии, владелец и дополнительные клиенты хранятся в `credentials.bin` под Windows DPAPI, может проверяться разрешённый IP. Локальный пульт/цикл использует loopback без пользовательского токена.
- **Данные рядом с EXE (не в Git):** `config.json`, `credentials.bin`, `siadesk_input.log`, `siad_desk_server.log`, папки `clipboard/`, `stage2/`, `temp/`, `target/` (сборка), `SiaDeskService.exe.old`. Публичный исходник содержит только `src/`, `build.rs`, `Cargo.toml`, `Cargo.lock`, `showcase/`, README/LICENSE/ARCHITECTURE.

## 3. Состав Rust-модуля

| Модуль | Задача |
|---|---|
| `main.rs` | режимы запуска, конфиг, инициализация `AppState`, менеджер службы/worker |
| `service.rs` | установка/работа Windows-службы, запуск worker в интерактивной сессии, права |
| `http.rs` | HTTP-маршруты, `AppState`, статус, конфиг, аутентификация, раздача кадров |
| `capture.rs`, `codec.rs`, `lz4.rs`, `dxgi.rs`, `monitor.rs` | захват рабочего стола, тайлы, JPEG/PNG/кодирование |
| `input.rs` | удалённые мышь/клавиатура, SendInput, журнал |
| `auth.rs` | владелец, сессии, дополнительные клиенты, DPAPI, IP |
| `passport.rs` | **этап 1:** один активный `sia.passport/1`, revision, peers |
| `stage2.rs` | **этап 2:** запросы получателя, приём чанков, проверка SHA-256, выдача ресурсов |
| `clipboard.rs`, `files.rs`, `config.rs`, `instance.rs` | прежний явный потоковый транспорт/файловый API, конфиг, ID экземпляра |
| `demo.rs` | демо-анимация для пульта |

## 4. Этап 1 — слот паспорта (`passport.rs`)

При копировании источник формирует лёгкий JSON `sia.passport/1` (`stage:1`, `transport:"metadata-only"`): `passport_id=<UnixTime>-<GUID>`, `sender_instance_id`, `direction`, `sender`, `recipient`, `items`, `totals`. Файлы/папки/текст/изображения описаны метаданными, размерами и SHA-256; **байты файлов в этом протоколе не передаются**.

- `POST /api/passport/publish` — принять паспорт в **единственный слот** `active`; `revision` увеличивается. Старые паспорта не копятся. В журнале: `паспорт <id>: принят в активный слот — направление… revision N; байты файлов не передаются`.
- `GET /api/passport/current?role=client|server&instance=<ID>` — снимок `{active, revision, passport, stored_at_ms, service_instance_id, peers, transport}`. `peers` обновляются при опросе, живут 10 секунд. При смене `service_instance_id` клиент/сервер начинают ревизию заново.
- `instance_id` процесса — `instance.rs`: `<UnixTime>-<GUID>`, не сохраняется; отдаётся в `/api/health`, `/api/status`, `/` и `service_instance_id`.
- Клиент/сервер сами сохраняют адресованный им паспорт в `PassportActive/<id>.json` и кладут этот **настоящий файл** в Windows clipboard. Служба не хранит полученные файлы этапа 1 и не скачивает их.

## 5. Этап 2 — ретранслятор реальных чанков (`stage2.rs`)

Служба — брокер между отправителем и получателем. Она не имеет доступа к исходным файлам; исходники остаются на ПК-отправителе и отдаются только после запроса получателя.

| Маршрут | Назначение |
|---|---|
| `POST /api/stage2/request` | получатель передаёт `{passport_id, passport, requester_role, target}`; создаётся сессия, извлекаются ресурсы `items` с `res_id`, `size`, `sha256` |
| `GET /api/stage2/requests?role=…&instance=…` | отправитель забирает просьбы только для своей роли и своего `sender_instance_id` |
| `POST /api/stage2/chunk?passport_id&res_id&index` | тело — байты ≤ **262144**; offset=`index*262144`; пишутся в `<exe>/stage2/<passport_id>/<res_id>.part`; `index=0` перезапускает ресурс; неверный порядок/размер отклоняется |
| `GET /api/stage2/status?passport_id` | `requested/uploading/ready/failed`, `total_files/done_files/total_bytes/received_bytes`, ошибка |
| `GET /api/stage2/res?passport_id&res_id` | готовый проверенный ресурс |
| `POST /api/stage2/done` | подтверждение/ошибка отправителя; `ready` только когда все ресурсы прошли проверку |

- На завершении каждого ресурса служба считает SHA-256 файла `.part` и сверяет с `items.sha256`; несовпадение → `status=failed`, ресурс удаляется. Размеры контролируются на каждом куске. Нулевой файл принимается одним пустым куском, его SHA-256 — хеш пустой строки.
- `resources` включают файлы, текст и PNG. Для текста/PNG служба хранит байты как ресурс `text`/`image`; клиент/сервер-получатель сам восстанавливает их в системный clipboard (`CF_UNICODETEXT`, PNG+CF_DIB).
- Сессия по одному `passport_id` идемпотентна: повторный `request` для `ready/requested/uploading` возвращает уже существующую сессию, байты не заливаются повторно. `failed` допускает новый запрос с чистого листа. TTL 30 минут, максимум 64 сессии; при старте службы временные `stage2/` и `clipboard/` очищаются. **Целевые папки, файлы и JSON-паспорта пользователя служба не трогает.**
- `src/stage2.rs` — новый модуль этапа 2; `http.rs` содержит `AppState.stage2`, маршруты зарегистрированы рядом с `/api/passport/*`.

## 6. Как шла отладка (шпаргалка на будущее)

1. **Этап 1, Service 0.1.80–0.1.83.** Ввод не работал из-за UIPI: SiaPublish запускал standalone exe medium integrity, а foreground-окно high. Решение: `startup_allowed` делегирует запуск установленной LocalSystem-службе; worker в пользовательской session 1; DACL позволяет интерактивным пользователям `SERVICE_START`/`RP`; `start_service_and_wait`, диагностика `SendInput`. Проверено реальным вводом. Затем добавлены `instance_id`, слот `passport.rs`; Service 0.1.83+/worker SYSTEM.
2. **Этап 1, буфер.** В клиенте/сервере найден и исправлен `CF_DIB BI_BITFIELDS` (маски 12 байт после заголовка); реальные правый клик=0 и Ctrl+V=1 проверены в обе стороны. `PassportActive` в клиенте/сервере создаётся через `Directory.CreateDirectory` при каждом обращении — иначе удаление папки у живого процесса ломает приём (`Could not find a part of the path`, инцидент 0.1.106, исправлено 0.1.107).
3. **Этап 2, Service 0.1.84.** Добавлены `stage2.rs`, маршруты `/api/stage2/*`, `AppState.stage2`, тесты: клиент→сервер папка 6 файлов/5 папок/1 800 348 байт SHA-256 OK; сервер→клиент 3 файла/5 папок/6 553 806 байт (MP3 26 кусков + 2 =28) SHA-256 OK. Повторная вставка → `ready` reuse, конфликты `(2)` без перезаписи; text 115 байт и PNG 147 байт восстановлены в clipboard. **Служба не удаляет целевые JSON.**
4. **Клиент 0.1.413** добавил только внешнюю Topmost-плашку приёма S→C. Служба и сервер не менялись.
5. **Публичный выпуск 25.12.2026 — SiaDeskService 0.1.85 release**, собран SiaPublish из этих же исходников в Release (Cargo-версия, exe, реестр, Store и тег совпадают). ZIP `SiaDeskService-0.1.85-release_25.12.2026_22-53.zip` (1 653 505 байт), SHA-256 `e257630ec171a56c3220a651bafb327741962d8aeae53946e5b30e96b2436f69`; проверка SiaPublish — «OK — всё на месте и в каталоге»; живой `/api/health` вернул `version=0.1.85`, host/worker работали от LocalSystem. Совместимые публичные пульт — SiaDeskServer 0.1.109, клиент — SiaDeskClient 0.1.414.
6. Приложение-пульт и пользовательский UI — в других репозиториях `SiaGlobe-dev/SiaDeskServer` и `SiaGlobe-dev/SiaDeskClient`.

## 7. Сборка, выпуск, безопасность

- Только **SiaPublish** по внутреннему `build.json` (не коммитится): release-режим, `create_zip:true`, версия в `Cargo.toml`; публичный ZIP, `SHA256SUMS.txt`, скриншоты — GitHub Releases; исходники — `main`; версии Cargo/exe/реестра/Store/тега совпадают.
- Rust offline-проверка: `cargo check --offline` с локальными `RUSTUP_HOME/CARGO_HOME` контура; публичная сборка — SiaPublish. `target/`, `temp/`, `stage2/`, `clipboard/`, `credentials.bin`, журналы, `*.log`, `*.exe`, `*.zip`, `build.json`, `docs/`, `HANDOFF.md` в Git не допускаются.
- Секреты (DPAPI-ключи, пароли, токены сессий, `credentials.bin`) не публиковать и не выносить в лог. Перед выпуском — `SiaVault scan`.
- Проверка после установки: `GET http://127.0.0.1:48803/api/health` → `{ok:true,version,instance_id}`, служба `SiaDeskService` RUNNING/LocalSystem; `/api/passport/current` отвечает; `/api/stage2/requests` доступен; есть journal-записи `стартует из …`, `запуск: передан системной службе … — SYSTEM-работник слушает 48803`.
- **Вход и локальная сеть.** `open_access` всегда принудительно false, `/api/auth/open` всегда 403. Логин и пароль обязательны. При включённом `trust_local_network` ключ устройства не спрашивается только у `127.0.0.1`/`::1`, у IPv4-подсетей, реально назначенных активным интерфейсам этого ПК (`GetAdaptersAddresses`, адрес + `OnLinkPrefixLength`), и у явно добавленных администратором `extra_trusted_ips` (отдельные IPv4/IPv6 или CIDR; /0 запрещён). Произвольные частные сети 10/8, 172.16/12, 192.168/16 и внешние адреса не доверяются, пока не входят в интерфейс или дополнительный список. При выключенном доверии ключ обязателен для всех. `local_networks` в `/api/status` и `/api/devices` показывает фактические CIDR этого ПК; `/api/devices` для локального пульта — `required: !trust_local_network`.
- **Экранная клавиатура `/m`.** На телефоне кнопка «Клавиатура» открывает компактную клавиатуру SiaDesk фиксированным наложением внизу поверх панели управления. Она не фокусирует скрытое поле, не вызывает системный IME и не меняет размеры `stage`/`canvas` и выбранный масштаб. Письменные символы отправляются как `t <Unicode>`, Backspace и Enter — как `k 8/13`; предусмотрены RU/EN, Shift, цифры и символы, пробел. Клавиши занимают почти всю ширину экрана, буквы крупные; Backspace с повтором при удержании находится в верхней строке справа, рядом с кнопкой «Скрыть». В `view`-режиме клавиатура закрыта и ввод не отправляется. Исходники мобильной страницы: `static/m/index.html`, `m.css`, `m.js`; они встроены в exe (`include_str!`), поэтому доставка клавиатуры пользователю требует обновления SiaDeskService.

## 8. Витрина

У службы нет собственного GUI: в `showcase/` лежат собственные тематические схемы-карточки (не скриншоты чужого пульта) `preview-*.webp` (760×451) / `screen-*.png` (1536×912) для LUMA-1, VECTRA-9, KIBER-7 и паспорта `program.{ru,en,zh}.json` с описанием роли, API и состава. Схемы выпущены 25.12.2026 для версии **0.1.85 release**: вверху каждого кадра написано «ТЕМАТИЧЕСКАЯ СХЕМА · НЕ СКРИНШОТ GUI», внизу — «Внешний вид условный: у службы нет собственного окна». На них показаны роли SiaDeskClient/SiaDeskServer, цепочка LocalSystem host session 0 → worker session 1, захват/ввод, API 48803, один active-паспорт с revision, ретранслятор чанков до 256 КБ с SHA-256 и границы ответственности. Это иллюстрации архитектуры, а не выдуманный интерфейс. На сайте/в Store карточка показывает системный компонент, работающий вместе с пультом и клиентом.

## Лицензия

MIT. Автор: Elena Me · SiaGlobe · https://siaplc.ru · https://vk.ru/siaplc. См. LICENSE.
