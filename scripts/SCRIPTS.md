# Pier — Scripts

## Файлы

| Файл | Назначение |
|------|------------|
| `build-from-source.sh` | Адаптивная сборка из исходников на сервере: подбирает профиль/jobs по RAM, гарантирует swap, затем вызывает install.sh |
| `lib-swap.sh` | Общая идемпотентная функция `ensure_swap` (подключается через `source` из build-from-source.sh и install.sh) |
| `install.sh` | Установка Pier как systemd-сервис (требует Docker) |
| `pier.service` | Systemd unit file |
| `pier-update.sh` | Самообновление из панели: ставится в `/usr/local/sbin/pier-update`, запускается от root через `pier-updater.service`/`.path` и повторяет путь `bootstrap.sh → install.sh` (без apt/Docker и без ufw) |
| `pier-updater.service`, `pier-updater.path` | Юниты самообновления: `.path` следит за `/opt/pier/data/update-request`, который кладёт панель; статус и лог — `/var/lib/pier-updater/` |
| `pier-maintenance.sh` | Обновление Docker и пакетов ОС из панели: ставится в `/usr/local/sbin/pier-maintenance`, запускается от root с фиксированным действием (`docker`, `os-security`, `os-all`, `apt-refresh`). Содержимое файла-запроса не читает |
| `pier-maintenance@.service`, `pier-docker-update.path`, `pier-os-security.path`, `pier-os-all.path`, `pier-apt-refresh.path` | Юниты этих действий: у каждого свой файл-запрос в `/opt/pier/data/`; статус и лог — `/var/lib/pier-updater/<действие>.json` и `.log` |
| `tests/maintenance_test.sh` | Тесты `pier-maintenance.sh` на подставных командах, root не нужен |
| `pier.env.example` | Пример конфигурации |

---

## Установка на сервер

```bash
curl -fsSL https://pier.team/install | sudo bash
```

Короткий адрес ведёт на `bootstrap.sh`: он ставит Docker, скачивает бинарники последнего
релиза с проверкой sha256 и запускает `install.sh`.

Свой бинарник (например, собранный из исходников), если Docker уже установлен:

```bash
sudo bash scripts/install.sh --binary ./pier            # порт по умолчанию 8443
sudo bash scripts/install.sh --binary ./pier --port 9000
```

---

## После установки

Dashboard: `http://<IP>:8443`

Первый визит: `http://<IP>:8443/setup` — создание admin-аккаунта.

```bash
# Логи
journalctl -u pier -f

# Статус
systemctl status pier

# Рестарт
systemctl restart pier

# Конфигурация
cat /opt/pier/.env

# Данные
ls /opt/pier/data/
```

---

## Обновление Pier

Из панели: **Обновления** → самообновление через `pier-update.sh` (см. таблицу выше).
Вручную — повторить команду установки; со своим бинарником — `sudo bash scripts/install.sh --binary ./pier`.

Конфигурация `/opt/pier/.env` сохраняется при обновлении.

---

## Сборка из исходников на сервере (адаптивная)

Когда на сервере нужно собрать `pier` из исходников (например, после `git pull`),
используйте `build-from-source.sh` — он сам подбирает стратегию под железо и **гарантирует
swap до сборки**, чтобы тяжёлые крейты (`aws-sdk-s3`, `aws-lc-sys`, `ring`) не падали по OOM
(`rustc ... signal: 9, SIGKILL`).

```bash
cd Pier
sudo bash scripts/build-from-source.sh -y      # подберёт профиль/jobs, дольёт swap, соберёт и установит
```

Стратегия по **физической** RAM:

| RAM | Профиль | Jobs |
|-----|---------|------|
| ≥ 6 ГБ | `release` | `nproc` |
| 3–6 ГБ | `release` | `ram_gb / 2` |
| < 3 ГБ | `release-lowmem` | 1 |

Полезные флаги: `--no-swap`, `--profile <release\|release-lowmem>`, `--jobs N`, `--no-install`, `--port`.

### Поведение swap (`lib-swap.sh`)

`ensure_swap FLOOR_MB TARGET_MB` создаёт `/swapfile`, добивая память на **дефицит**.
Желаемый **суммарный** swap = `min( max(FLOOR, TARGET − RAM), 2 × RAM )`, далее доливается
только разница к уже имеющемуся swap (округление вверх до ГиБ):

- **Floor 4 ГБ** (`SWAP_FLOOR_MB`) — аварийный клапан против OOM **даже на сильном сервере**
  (16 ГБ RAM → всё равно 4 ГБ swap; 16 ГБ + уже 2 ГБ swap → добавит 2 ГБ, **итого 4 ГБ**).
- **Build target** — `RAM + swap` доводится до цели: `release` → 6 ГБ, `release-lowmem` → 4 ГБ.
- **Cap 2×RAM** — крошечные VPS не получают избыточный swap: **1 ГБ RAM → 2 ГБ swap** (а не 5 ГБ).
- `swap = RAM` сознательно не используется (недобор на слабых VPS, перерасход диска на жирных).
- **Disk-cap:** держит запас под артефакты сборки (`SWAP_DISK_HEADROOM_MB`, дефолт 4096). Если
  желаемый swap не влезает — **урезает** до помещающегося (вниз до ГиБ), а не пропускает молча;
  если свободно <1 ГБ сверх запаса — пропускает с `WARN`.
- **Идемпотентно:** повторный запуск не пересоздаёт swap и не дублирует строку в `/etc/fstab`.
- При создании swap выставляет `vm.swappiness=10` (best practice для серверов) — но **только если**
  текущее значение дефолтное `60`; кастомную настройку оператора не трогает. `0` не используется
  (риск OOM при наличии swap).

Переменные окружения: `SWAP_DISK_HEADROOM_MB` (запас диска под сборку), `PIER_SKIP_SWAP=1` (отключить
swap в install.sh).

`install.sh` тоже подключает `lib-swap.sh` и держит **floor 4 ГБ** как рантайм-страховку
(для pier + buildkit-сборок образов). Это **не лечит** OOM самой сборки `pier` — для этого нужен
`build-from-source.sh` (swap **до** компиляции). Отключить swap в install.sh: `PIER_SKIP_SWAP=1`.
