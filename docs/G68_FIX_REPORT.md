# G6.8-FIX — отчёт (контрольная точка B)

> **Уточнение PR №3 («RAM ADVISORY HOTFIX», 2026-11-29).** Отчёт —
> историческая запись этапа G6.8. Описанный здесь жёсткий RAM-допуск
> (`ram_admission`, `hardware_ram_preflight`, отказ по эвристической
> оценке), fallback min(total/2, 4096) и `SHTORM_GUI_RAM_ASSUME_MB`
> УДАЛЕНЫ: с PR №3 оценка RAM — предупреждение, а не условие запуска
> (docs/PARALLEL_LIMITS.md §4a, docs/RAM_ADVISORY_HOTFIX.md).

Дата: 2026-11-28. Платформа: macOS 13.7.8 (22.6.0, arm64), MacBook Air M1
(8 логических ядер, 16 ГиБ), ONNX Runtime 1.23.2 arm64, Rust stable.

- **Baseline (review, контрольная точка A):** `57da6e1` (production —
  `4cf5b5d`, review-тесты — `0e6dd84`).
- **Fix (B):** `70d95df..0874db6`.
- **Fix recheck (B1/B2):** `35655f6` (RAM/R11), `ea17546` (parity-харнесс),
  `9f28d7c` (shutdown) + этот отчёт/документация.
- **Задание:** `docs/tasks/G68_G69_G610.md` §2 и приёмка контрольной точки A
  (комментарий PR #1 «G6.8 REVIEW ACCEPTED»).
- **PR:** zelenukhin/PocketTTS-GUI-Rust-Mac #1, ветка
  `task/g68-review-g69-research-g610-profiles`. Не слит, master не менялся.

Все исправления — по подтверждённым findings review. Новых возможностей и
изменений семантики синтеза (EOS/seed/чанкование/паузы/формат) нет: CLI
smoke совпал с прежним эталоном побитово (см. §5).

---

## 1. Таблица: finding → commit → тест → результат

| ID | Commit | Что изменено | RED/проверка до | GREEN/после |
|---|---|---|---|---|
| **R1** High | `0ba3a39` | `execute_batch_hybrid` загружает `char_rules` и передаёт их в `pipeline_options` диспетчера; child правила повторно не применяет | `real_g68_char_rules_parity_p1_p2`: P1 428 924 / P2 484 124 байта; SHA `885a2ecf…` / `1462600e…` (review) | P1W2C1 / P1W2C2 / P2W1C2 — 428 924 байта, SHA `885a2ecf387fc38820b2a952bada70c52aa5ddac4bd93dee5e9d1b221ae51b0f` (real, INT8) |
| **R2** High | `dfe4c30`, `35655f6` | purgeable и speculative не складываются; формула — bounded-эвристика (B1, §2.1) | свойство модели: purgeable менял результат | `purgeable_is_never_double_counted` |
| **R3** Med | `dfe4c30`, `35655f6` | B1: верхняя граница пересечения + haircut/guard, нижняя граница L, swap НЕ кредитуется, `free_at_measurement_mb`, fallback `min(total/2, 4096)`; кэш + TTL; real-режим для тестов | — | `available_model_pressure_and_swap_policy`, `heuristic_bounds_and_distribution_counterexample`, `ram_unknown_uses_conservative_fallback` |
| **R4** Med | `0ba3a39` | preflight проверяет РОВНО запрошенную конфигурацию, некорректную отвергает явно; исполняется та же конфигурация | код: preflight зажимал копию, исполнение — исходную | `preflight_uses_exact_config_and_fake_only_when_active`, `invalid_parallel_config_rejected_explicitly` |
| **B2** recheck | `ea17546` | parity-кейсы валидны (C≤P×W), не меняются при подготовке, покрытие P1 И P>1, фактические Pocket, свежий замер на кейс (`with_real_measurement`) | бывший P1W2C4 молча зажимался до C2 и считался отдельным кейсом | валидация кейсов + SKIP с точным покрытием (§5.2) |
| **R5** Med | `58c5684` | проверки «создано 8 воркеров» и «задачи распределялись» разделены; потери/дубли/порядок не ослаблены | 1 падение / 13 полных прогонов | 6 полных прогонов (debug/release) — 0 падений |
| **R6** Med | `5ee8633` | при загрузке зажимается только параллельная секция; заметка — точный diff всех полей | код: `clamped()` правил temperature/threads и автоперезаписывал | `load_clamps_only_parallel_section_and_reports_exact_diff` |
| **R7** Med | — | **DEFER до G6.10** (см. §7) | — | `detect_profile` не используется production; политика профилей — G6.10 |
| **R8** Med | `0ba3a39` | переносимые real-тесты: `SHTORM_TEST_ONNX_BASE/VOICE/FFMPEG/VOICE_P2B3`, проектные модели по умолчанию, явный SKIP | Windows-константы `C:\…` | real-тесты запущены на macOS; в отчёте различаются executed/skipped (§5) |
| **R9** Med | `dfe4c30` | process-global `SHTORM_GUI_RAM_ASSUME_MB` не читается тестовой сборкой; thread-local `inject_caps` и `with_real_measurement` (B2) | env видели параллельные тесты | RAM-тесты job и real-тесты на инъекции/реальном режиме; параллельный прогон зелёный |
| **R10** Low | `0ba3a39` | `decide_topology` тотален при P/W=0; job-API отвергает нули до topology | `clamp(1,0)` паниковал | `invalid_parallel_config_rejected_explicitly` |
| **R11** Low | `0ba3a39`, `35655f6` | `MAX_IPC_WORKERS = 256` — единый источник в `hwlimits`, входит в W-диапазоны/клампы GUI | 4096 воркеров × 5 сессий | `protocol_worker_limit_is_consistent_with_validation` (N=1024 → W≤256) |
| **R12** Low | `0ba3a39` | legacy-путь G6.6 использует `par.ort_threads` | T брался из `GuiSettings.threads` | код + существующие real_g67 сравнения |
| **R13** Low | `5ee8633` | нейтральная формулировка, T в diff, заметка в журнале | «уменьшена», без T, только tooltip | тот же тест R6 |
| **R14** Low | `5ee8633` | неизвестные ключи внутри `parallel_cpu` round-trip (`parallel_extra`) | терялись при save | `nested_unknown_parallel_keys_round_trip` |
| **R15** Low | `5ee8633` | `.changed()` вместо `.clicked()` | headless: clicked=true, changed=false для выбранного | `clicking_selected_value_is_not_a_change` |
| **R16** Low | `0ba3a39` | журнал P>1: фактические P×W, `pause_samples`, пик буфера; 10/18 — полные проверки | workers=C, паузы 0, 10/18 только Completed | `chunkpipe_e2e_fake_ten_and_eighteen_children` (журнал/фазы/черновики/reap) |
| **R17** Low | docs | формула RAM, ≈2.1 мкс, пресеты/RAM, заметка в журнале | «~8 мкс», «free+inactive+purgeable» | `docs/PARALLEL_LIMITS.md`, `docs/MACOS.md` |
| **R18** Low | `0ba3a39` | настоящий SHA-256 (dev-dependency `sha2`) | возвращалось `len=…` | real-тесты печатают SHA256 |
| **R19** Low | `70d95df` | проверка sun_path, фолбэк в /tmp, уникальные имена, очистка только своих старых файлов | длинный TMPDIR → ENAMETOOLONG; осевшие файлы | `socket_path_length_and_unique_names`, `stale_cleanup_only_own_old_files` |
| **R20** High | `0ba3a39` | cancel проверяется ПЕРЕД Finalizing (точка решения G5.1) | отмена после последнего чанка публиковала файл | `chunkpipe_cancel_after_last_chunk_does_not_publish` (старый файл не заменён при overwrite) |
| **R21** High | `0ba3a39`, `9f28d7c` | `Stopped` — воркер, `Exiting` — процесс; shutdown ждёт/reap'ает всех; ошибка kill/wait ≠ reap, bounded join | живой child с W−1 Pocket утекал | `chunkpipe_e2e_worker_error_keeps_process_alive` (+ `children_reaped`) |
| **R22** High | `70d95df` | listener закрывается после accept; `mem::forget` удалён (Unix) | 1 fd на child | `accept_cycles_do_not_leak_fds` (отдельный процесс: 12 циклов, FD_DELTA=0, LEFTOVER=0) |
| **R23** Med | `0ba3a39` | отмена до старта не спавнит процессы и не грузит Pocket (P>1 и P=1) | спавнил P×W | `chunkpipe_cancel_before_start_spawns_nothing` |
| **R24** Med | `0ba3a39` | гибель процесса — самозавершение `suicide_after_first_chunk` после реально обработанного чанка; внешний `kill(pid)` удалён | безусловный SIGKILL по сохранённому PID через 30 с | `chunkpipe_e2e_fake_child_death_partial_recovery` |
| **R25** Med | `0ba3a39` | fake-обход RAM только при фактическом fake (P>1); P=1 — допуск обязателен | SHTORM_G62_FAKE отключал допуск и для P=1 | `preflight_uses_exact_config_and_fake_only_when_active` |
| **R26** Low | `0ba3a39` | watchdog чистит busy; `ChunkFailed` проверяет `pos`; нет `BatchWorkersReady(0)`; K/N по плану | код | chunkpipe E2E + job-тесты |
| **R27** Low | `0ba3a39` | macOS `process_alive` = `kill(pid,0)`+EPERM; `children_reaped` в outcome — фактический wait/reap | Windows tasklist → всегда false | E2E child-death / worker-error / 10/18 / M2: `children_reaped == children_spawned` |

---

## 2. Решения, требующие обоснования

### 2.1 Модель доступной RAM (R2/R3, повторное ревью B1)

> **G6.9 v4 (2026-11-29):** Normal-кредит калиброван с U/2 до U
> (Warning U/4, Critical/Unknown free, cap по physical total) по
> согласованию ревью; см. `docs/PARALLEL_LIMITS.md` и
> `docs/G69_M1_PARALLEL_RESEARCH.md`. Описанная ниже v3 — историческая
> база G6.8.

Первичные источники: SDK `mach/vm_statistics.h`, XNU
`osfmk/vm/vm_resident.c`, `vm_swap.c`.

**Границы знания по агрегатам.** `vm_statistics64` не отдаёт разбиение
очереди inactive на file-backed/anonymous. Поэтому:

- верхняя граница file-backed inactive:
  `U = min(inactive_count, external_page_count)` — это ВЕРХНЯЯ граница
  пересечения множеств, НЕ фактическое пересечение. Пример: inactive =
  external = 5000, все external в active, все inactive anonymous →
  пересечение 0, а U = 5000;
- доказуемая нижняя граница (максимум из двух независимых оценок):
  `L = max(inactive − internal, external − (active + wire + speculative))`.
  На загруженной машине anonymous доминируют, и L часто равен 0 (проверено
  на реальном снимке); поэтому L НЕ используется для допуска — он
  документирует предел знания, а не выдаётся за доступную память.

**Допуск — явно ограниченная эвристика** (distribution-blind):

```
available = free_count + U / 2     // давление Normal
available = free_count + U / 4     // давление Warning
available = free_count             // Critical или Unknown (отказ API)
```

- Максимальная переоценка эвристики равна самому кредиту: `≤ U/2`
  (Normal), `≤ U/4` (Warning). Это записано в коде/документации; резерв
  1500 МиБ НЕ объявляется доказательством покрытия ошибки.
- dirty file-backed страницы могут требовать writeback — это входит в
  запас (haircut).
- `free_count` — только диагностика «свободно на момент замера»
  (`RamAdmission.free_at_measurement_mb: Option<u64>`); это НЕ гарантия
  будущего выделения. Если замера не было (fallback/подмена/synthetic
  caps), свободная часть НЕ показывается числом. GUI/отказ разделяют
  «оценку» и «свободно на момент замера».
- `purgeable_count` не складывается (резидентные страницы уже в
  active/inactive — R2); `speculative_count` уже в free (SDK);
  compressor занят чужими данными.
- **Swap в сумму не входит:** свободный swap — не свободная физическая
  RAM; выгрузка anonymous-страниц требует I/O и времени, а текущий
  `xsu_avail` ничего не говорит об устойчивой пропускной способности.
  `vm.swapusage` снимается ТОЛЬКО для диагностики (в сумме и guard-е не
  участвует), кредита не даёт
  (в отличие от первой редакции B — удалено по требованию ревью).
- Fallback при отказе API: `min(total_ram/2, 4096 МиБ)`; раздельных
  данных нет — `free_at_measurement_mb = None`, `measured=false`,
  `short_line` пишет «свободная часть неизвестна» (B-final: без ложного
  «свободно N ГБ» при отсутствии замера).
- Кэш: N и объём RAM — `OnceLock`; динамическая оценка — TTL 1.5 с;
  `detect_fresh()` перед запуском — без кэша. Real-тесты используют
  thread-local режим `with_real_measurement()`: detect/detect_fresh
  работают как production, без замороженного снимка и без env (B2).

Проверено инъекционными тестами: контрпример с одинаковыми агрегатами и
разным распределением страниц (L=0, U=5000, кредит = U/2 — эвристика не
выдаётся за пересечение), L ≤ U, нулевой/свободный/исчерпанный swap не
меняет оценку, Warning=U/4, Critical/Unknown=free, fallback-политика,
переполнения u32.

**Следствие на загруженной машине (эта сессия):** 16 ГиБ, давление
warning, `free` 0.3–0.6 ГиБ, U ≈ 2.0–2.1 ГиБ → оценка 0.7–1.0 ГиБ.
Поэтому реальные INT8/FP32 parity-кейсы (2 Pocket требуют 2.8–3.6 ГиБ)
честно SKIP; эвристика НЕ поднималась ради допуска тестов. Это осознанный
рост ложных отказов; границы и риск зафиксированы в §6.

### 2.1a Что изменилось после повторного ревью (B1/B2)

- **B1:** верхняя граница пересечения больше не называется доступной
  file-backed памятью; добавлены L/U, haircut, guard Warning/Critical/
  Unknown, раздельные «оценка/свободно на момент замера»; swap-кредит
  удалён; добавлены контрпример и тесты политики. Комментарий про
  Unknown приведён к коду (free only).
- **B2:** parity-кейсы валидируются (C ≤ P×W и др.) и не меняются при
  подготовке; логируются фактическая конфигурация, P×W и загруженные
  Pocket (`pool_loads == planned`); кейс-повтор (бывший P1W2C4→C2) больше
  не считается независимой топологией; покрытие требует P1 И P>1;
  успешные кейсы сравниваются всегда, неполное покрытие — явный SKIP.
  Свежий замер на каждый кейс (`with_real_measurement`), не один снимок.
- **R11:** `MAX_IPC_WORKERS=256` — единый источник в `hwlimits`; W в
  GUI/клампах/валидации ограничен им же, поэтому Init не отвергает
  предложенную топологию.
- **shutdown_all:** подтверждённый reap (ошибка kill/wait ≠ завершение),
  join reader-потока только после подтверждения, иначе отсоединение с
  логом; Drop — ограниченное ожидание. Остаточная граница (unkillable/
  D-state) документирована.

### 2.1b B-final — завершающие исправления условной приёмки B

**B-final 1 (диагностика RAM).** `RamAdmission.guaranteed_mb` заменён на
`free_at_measurement_mb: Option<u64>`: это `free_count` НА МОМЕНТ ЗАМЕРА,
только диагностика, не гарантия будущего выделения.

- Fallback при отказе API: `free_at_measurement_mb = None`
  (`measured=false`) — `short_line` пишет «свободная часть неизвестна»,
  а не «гарантированно свободно 4 ГиБ»; admission не менялся.
- Synthetic override/подставные caps: замера нет → `None`; в строке
  «свободная часть не измерялась», без числового free.
- Реальный замер: «свободно на момент замера X» (не «гарантированно»),
  в отказе — «это не гарантия будущего выделения».
- `vm.swapusage` снимается ТОЛЬКО для диагностики (в сумме и guard-е не
  участвует) — комментарии приведены в соответствие.
- Тесты: fallback/override не показывают ложного free-числа, реальный
  замер показывает «на момент замера», admission не изменён.
- Uniqueness parity-кейсов проверяется по `(P,W,C,T)`, а не только по
  тегу.

**B-final 2 (bounded shutdown).** Блокирующий `Child::wait()` после kill
удалён из chunkpipe полностью (включая init-failure, startup timeout,
send-failure, watchdog и shutdown_all): используется `poll_exit` —
ограниченный polling `try_wait` (2 с), никакого wait без подтверждения
выхода. `kill_and_reap` возвращает false при неподтверждённом выходе —
процесс НЕ считается reaped и не входит в `children_reaped`; пишется
предупреждение об остаточной границе. Reader-поток join'ится через
`join_bounded_detached` (is_finished + 2 с), иначе отсоединяется с логом.
`ChildProc::Drop` — тот же ограниченный polling. Тест `poll_exit`:
живой процесс → None без блокировки, после kill → статус, уже вышедший
процесс (код 7) → статус. Прямое владение `Child`, kill по сохранённому
PID не используется; IPC не рефакторился.

### 2.2 R1 — почему char_rules терялись и почему фикс минимален

План чанков (`model_text`) строится **диспетчером** (`build_file_tasks` по
`ChunkPipeParams.opts`), а дочерний процесс получает уже готовый
`model_text` и правила повторно НЕ применяет. `execute_batch_hybrid`
строил opts с `char_rules=None` → P>1 терял правила. Фикс: тот же
`load_char_rules`/`pipeline_options`, что и у остальных production-путей;
единый план не менялся.

RED (review): P1 428 924 байта `885a2ecf…`, P2 484 124 байта
`1462600e…`. GREEN (fix, real INT8, T=2, seed 42):
P1W2C1/P1W2C2/P2W1C2 — 428 924 байта, SHA `885a2ecf…`.

### 2.3 R20/R21 — точка решения и жизненный цикл

- G5.1: проверка `cancel` стоит непосредственно перед `Finalizing`; после
  входа в ветку отмена публикацию не отзывает. Отмена в окне «последний
  чанк выдан → Finalizing» даёт `Cancelled`, старый файл при
  `overwrite_existing` остаётся побайтово неизменным.
- `Ev::Stopped` — завершение одного воркера (в т.ч. после ошибки движка);
  `Ev::Exiting` — процесс. Процесс с уцелевшими воркерами продолжает
  работу; `shutdown_all` отправляет Shutdown всем, ждёт `try_wait` каждого
  своего `Child`, по таймауту kill'ит только свой, join'ит reader-потоки;
  `ChildProc::Drop` — страховка. `children_reaped` — фактический reap.

### 2.4 R22/R19 — IPC-ресурсы

- `PipeServer::accept` забирает имя, listener падает обычным Drop,
  `PipeEnd` владеет сокет-файлом. `mem::forget` остался только в Windows-
  ветке (там HANDLE действительно переходит к PipeEnd).
- Имена: `pockettts-<tag>-<pid>-<nanos>-<attempt>.sock` — уникальны в
  процессе и после PID-reuse; длина проверяется против `sun_path`
  (104 macOS / 108 Linux), длинный TMPDIR → `/tmp`.
- Очистка: только `pockettts-*-<pid>-*` старше 5 минут (живой сервер ждёт
  клиента ≤60 с). **Connect-пробы удалены**: проба «жив ли чужой сокет»
  занимала accept-слот другого сервера и под параллельной нагрузкой ломала
  E2E (наблюдалось как «подключился посторонний процесс»).

### 2.5 Точность оценок 1100/700 МиБ

Не менялись (ТЗ/ревью: без новых измерений). В этой сессии INT8-оценка
700 МиБ не перемерялась — **ограничение** (в Windows-исследовании
CPU_BATCH она не измерялась на macOS); FP32 1100 МиБ подтверждена прежними
замерами. Пиковая RAM загрузки моделей/денойза/ffmpeg не сэмплировалась.

---

## 3. Изменённые файлы

- `crates/gui/src/ipc.rs` — R22/R19.
- `crates/gui/src/hwlimits.rs` — R2/R3/R9: модель, кэш, инъекция caps,
  тесты.
- `crates/gui/src/chunkpipe.rs` — R16/R20/R21/R23/R24/R26/R27: жизненный
  цикл, точка решения, reap, диагностика; тесты.
- `crates/gui/src/hybrid.rs` — R21/R24/R27: `Stopped`/`Exiting`, тестовые
  внедрения, `children_reaped`, `process_alive`, `MAX_IPC_WORKERS=256`.
- `crates/gui/src/job.rs` — R1/R4/R8/R10/R12/R18/R23/R25: preflight,
  char_rules, переносимые real-тесты, SHA-256, FP32/INT8 parity.
- `crates/gui/src/app.rs`, `settings.rs` — R6/R13/R14/R15.
- `crates/app-core/src/pipeline.rs` — R5.
- `crates/gui/Cargo.toml`, `Cargo.lock` — dev-dependency `sha2` (R18).
- Документация: `docs/PARALLEL_LIMITS.md`, `docs/MACOS.md`, `AGENTS.md`,
  `docs/G6_7_UNIFIED_CHUNK_POOL.md`, `HANDOFF.md`, этот отчёт.

---

## 4. RED/GREEN по каждому дефекту

RED зафиксирован либо воспроизведением до фикса (R1 — реальные WAV,
R5 — флейк, R15 — headless-семантика egui, R22 — утечка fd по коду), либо
кодом/тестом, который до фикса падал/не проходил (R2 свойство модели,
R20/R21 сценарии, R24 опасный killer). Новые тесты в GREEN-прогоне
перечислены в §1. Отдельных «красных» артефактов в репозитории не
оставлено: R1-тест после фикса зелёный и помечен `#[ignore]` только по
тяжести (реальный синтез).

---

## 5. Прогоны

### 5.1 Сборка и тесты

| Команда | Результат |
|---|---|
| `cargo fmt --check` | чисто |
| `cargo clippy --all-targets` | 0 предупреждений |
| `cargo test --workspace` (debug) | **358 passed / 0 failed / 21 ignored** |
| `cargo test --workspace --release` | **358 passed / 0 failed / 21 ignored** |
| `cargo build --release` | успешно |

Ignored — 18 прежних тяжёлых real/fake-батарей + 2 review-теста + FP32
parity. «358 passed» не выдаётся за доказательство ignored-тестов:
реальные прогоны — §5.2–5.4. Новые тесты повторного ревью:
`heuristic_bounds_and_distribution_counterexample`,
`available_model_pressure_and_swap_policy`,
`protocol_worker_limit_is_consistent_with_validation`, `poll_exit_is_bounded_and_reaps`
и обновлённые parity/R1-harness/диагностика free-at-measurement.

### 5.2 Реальный production-паритет (execute_batch, не CLI)

**Исторический прогон G6.8-FIX (модель RAM v2, до повторного ревью).**
Fast INT8, T=2, seed 42, один и тот же текст; успешно выполнены:
P1W2C1, P1W2C2, P2W1C2 — 734 924 байта, SHA256
`ec371975fcf9fcbfb3dd8104e17870dec7edcdf99dfb93eec499448d9358636a`
у всех. Четвёртый кейс того прогона (`p1w2c4`) был НЕ отдельной
конфигурацией: C=4 > P×W=2 молча зажимался до C=2 (B2) — из доказательств
исключён. R1-тест того же прогона: P1W2C1/P1W2C2/P2W1C2 — 428 924 байта,
SHA `885a2ecf…` (RED до фикса: P2 484 124 байта `1462600e…`).
Эти результаты относятся к прежней модели допуска и НЕ переобъявляются
как доказательство при модели v3.

**Повторный прогон (модель v3, B1; эта машина под нагрузкой).** Свежий
замер на каждый кейс, кейсы валидны и не меняются при подготовке,
логируются фактическая конфигурация/P×W/загруженные Pocket.

| Тест | Кейсы | Исполнено | Результат |
|---|---|---:|---|
| `real_g68_parity_pwc_int8` | 7 (P1W1C1, P1W2C1, P1W2C2, P2W1C1, P2W1C2, P1W3C3, P2W2C2) | **0** | SKIP: оценка RAM 1.0 ГиБ при требуемых 2.1–4.2; покрытие P1/P>1 не достигнуто |
| `real_g68_char_rules_parity_p1_p2` (R1) | 5 (P1W1C1, P1W2C2, P2W1C1, P2W1C2, P1W3C3) | **0** | SKIP: оценка 0.7 ГиБ; покрытие P1/P>1 не достигнуто |
| `real_g68_parity_pwc_fp32` | 7 | **0** | SKIP: оценка 0.7 ГиБ при требуемых 3.6–5.8 |

Причина: `free` 0.3–0.6 ГиБ, давление warning, `U ≈ 2.0–2.1 ГиБ` →
эвристика `free + U/4 ≈ 0.7–1.0 ГиБ`. RAM-допуск НЕ обходился, эвристика
не поднималась ради тестов, сторонние процессы не трогались, бесконечного
ожидания не было. Паритет под моделью v3 на этом стенде в этой сессии
НЕ подтверждён — это честный SKIP с точным покрытием, а не приёмка.

### 5.3 Реальная матрица M1 (Fast FP32) под моделью v3

`real_g68_m1_matrix` (2 файла × 3 чанка, реальные detect/detect_fresh,
до загрузки моделей). При оценке ≈0.8 ГиБ:

- выполнено: **нет**;
- отказы с числами (все ожидаемые): P1W2C2T4 (3.6), P2W2C4T2 (5.8),
  P3W1C3T2 (4.7), P4W1C4T2 (5.8), P4W2C8T1 (10.1), P1W8C8T1 (10.1),
  P8W1C8T1 (10.1), P2W1C2T2 (3.6);
- отказы происходят ДО спавна процессов/загрузки моделей; сообщение
  называет требуемое, оценку и гарантированно свободную часть.

Исторические прогоны на 5–6.5 ГиБ (формула v1) остаются в
`docs/PARALLEL_LIMITS.md` §8.3 с пометкой и не экстраполируются на v3.

### 5.4 CLI smoke (детерминизм синтеза)

```
printf 'Съешь же ещё этих мягких французских булок, да выпей чаю.' > /tmp/pockettts_smoke.txt
./target/release/synthesize --model-dir models/ru-v2-fast --voice "$V" \
  --text-file /tmp/pockettts_smoke.txt --out out/g68fix_smoke_a.wav --threads 4
./target/release/synthesize ... --out out/g68fix_smoke_b.wav --threads 4
```

Оба файла: SHA256
`49a8ad381da4579ecc68f19ba70287f88d1eb62265c31dcee4ec5a1ecaf07c99` —
прежний эталон; код синтеза в повторном ревью не менялся. CLI smoke не
заменяет production parity (§5.2).

### 5.5 Real vs fake

- **Real (модели + ORT):** исторический INT8 parity (3 валидные
  конфигурации) и R1 GREEN (3 конфигурации) — модель допуска v2; в
  повторном ревью все parity-кейсы SKIP по RAM (0/7, 0/5, 0/7); CLI smoke
  ×2; матрица M1 — отказы RAM.
- **Fake (реальные дочерние процессы, без ONNX):** 3/4/8/10/18 процессов,
  гибель процесса, ошибка одного воркера, отмена у публикации, отмена до
  старта, fd/reap/уникальные сокеты.
- **Только инъекционные данные:** модель RAM (включая контрпример
  распределения и границы L/U), CPU/RAM-матрица N=8/10/15/18/32/64 ×
  FP32/INT8, overflow, fallback, C<P×W, pressure/swap, протокольный
  предел W.

## 6. Ограничения и непроверенное

- **Под моделью RAM v3 реальный P/W/C-паритет и R1 в этой сессии НЕ
  переисполнены**: на загруженной машине (pressure warning, free 0.3–0.6
  ГиБ) оценка 0.7–1.0 ГиБ < требуемых 2.1 ГиБ даже для 1 Pocket.
  Покрытие зафиксировано точно: INT8 0/7, R1 0/5, FP32 0/7.
  Исторические GREEN-прогоны модели v2 (3 валидные конфигурации, SHA
  `ec371975…`; R1 `885a2ecf…`) сохранены как таковые, но не
  переобъявляются.
- **Эвристика RAM**: возможны и переоценка (если inactive в основном
  anonymous/dirty), и недооценка (file-backed inactive больше кредита).
  Максимальная переоценка = кредит (U/2 Normal, U/4 Warning); резерв
  1500 МиБ — типичный запас, НЕ доказательство. На загруженной машине
  риск ложного отказа высок (что и наблюдается); ложных допусков в
  сессии не было.
- **Swap**: не кредитуется сознательно; `vm.swapusage` — диагностика и
  guard, не «свободная RAM». Цена — отказ там, где система могла бы
  выгрузить anonymous-страницы с I/O.
- **FP32 2 Pocket** (3.6 ГиБ с резервом) не проходят при текущей нагрузке;
  INT8 700 МиБ/Pocket на macOS не перемерялась; пиковая RAM
  загрузки/денойза/ffmpeg не сэмплировалась — обязательная задача
  измерений G6.9 при доступных ресурсах, не доказанный результат.
- **Матрица M1** под v3 не выполнена (все отказы); числа формулы v1
  (5–6.5 ГиБ) к v3 не применяются.
- 10/18 процессов проверены fake-движком; реальный INT8-прогон 8 Pocket
  на свободной 16-ГиБ машине — по-прежнему открытый пункт.
- **shutdown_all, остаточная граница:** процесс, который не удалось
  дождаться после kill (D-state/аномалия прав), не считается reaped,
  логируется, его reader-поток отсоединяется после таймаута. Такие
  процессы выходят за гарантию «осиротевших нет»; воспроизвести это
  штатными средствами нельзя, scope не расширялся.
- Windows-путь (Named Pipes/Job Object/GlobalMemoryStatusEx) не
  проверялся; Windows-оценка RAM (ullAvailPhys) осталась прежней.
- `SHTORM_GUI_RAM_ASSUME_MB` — production-диагностика; в тестовой сборке
  не читается (R9), real-тесты используют `with_real_measurement`.
  Прямой обход RAM-допуска не использовался.
- R15 воспроизведён headless на уровне семантики egui-виджета; полный
  клик по popup ComboBox в headless не автоматизирован.
- R7 (профили/`detect_profile`) — **DEFER до G6.10**.

## 7. DEFER

**R7 — политика пресетов и `detect_profile`.** `preset_optimal_for`/
`preset_productive_for` пишут `profile`, а `detect_profile` узнаёт только
канонические `(1,2,C=2,T=4)`/`(1,4,C=4,T=1)`; после аппаратной/RAM-
адаптации ярлык профиля может расходиться с фактическими P/W/C/T.
Production `detect_profile` не вызывает; функционально ничего не
пересчитывается. Причина отсрочки: приёмка A прямо запрещает менять
политику пресетов до G6.10; правка потребует согласованных правил
профилей из исследовательского этапа G6.9. Зафиксировано в
`docs/PARALLEL_LIMITS.md` §9.

---

## 8. Команды воспроизведения

```bash
cd /Volumes/T7/Zcode/PocketTTS-GUI-Rust-Mac
cargo fmt --check
cargo clippy --all-targets
cargo test --workspace
cargo test --workspace --release
cargo build --release

export ORT_DYLIB_PATH="$PWD/deps/onnxruntime/lib/libonnxruntime.dylib"
export SHTORM_TEST_VOICE="/Volumes/T7/Temp/models/Microsoft Brian.wav"

# R1 RED→GREEN (real INT8, char_rules)
cargo test -p pockettts-gui-rust --release --lib \
  real_g68_char_rules_parity_p1_p2 -- --ignored --nocapture --test-threads=1

# production P/W/C parity INT8 / FP32
cargo test -p pockettts-gui-rust --release --lib \
  real_g68_parity_pwc_int8 -- --ignored --nocapture --test-threads=1
cargo test -p pockettts-gui-rust --release --lib \
  real_g68_parity_pwc_fp32 -- --ignored --nocapture --test-threads=1

# реальная матрица (под новой моделью — большая часть откажется по RAM)
cargo test -p pockettts-gui-rust --release --lib \
  real_g68_m1_matrix -- --ignored --nocapture --test-threads=1
```

---

## 9. Вывод

Findings review закрыты адресными изменениями; повторное ревью B1/B2
устранено: RAM-модель больше не выдаёт верхнюю границу пересечения за
доступную память (явная эвристика с haircut/guard, доказанная нижняя
граница, без swap-кредита, раздельные «оценка/свободно на момент замера»),
parity-харнесс требует валидных неизменных кейсов и покрытия P1/P>1 и
делает свежий замер на каждый запуск. R11 согласован с входной
валидацией; shutdown_all не считает процесс завершённым при ошибке
kill/wait и не блокируется в join.

Реальный паритет под моделью v3 в этой сессии не переисполнен: машина под
сторонней нагрузкой, RAM-допуск (как и требуется) отказал всем кейсам;
покрытие зафиксировано точно (0/7, 0/5, 0/7), эвристика не поднималась
ради тестов. Исторические GREEN-прогоны модели v2 сохранены с оговоркой.
Семантика синтеза не изменялась (код синтеза не трогался). G6.9/G6.10 не
начинались; PR не слит; master не менялся.
