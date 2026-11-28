# G6.9 — исследование параллелизма на M1 16 GiB

**Статус: BLOCKED — RAM.** Исследование не объявляется READY: на текущем
стенде RAM-допуск v3 отклоняет все кейсы (0 реальных прогонов), поэтому
измеримых результатов G6.9 нет. Ниже — точная диагностика, готовая
методика, harness и команды возобновления.

Дата снимка: 2026-11-28. PR #1, ветка
`task/g68-review-g69-research-g610-profiles`. G6.10 не начинался.

---

## 1. Стенд

| Параметр | Значение |
|---|---|
| Модель | MacBook Air `MacBookAir10,1`, Apple M1 |
| CPU | 8 логических: 4 P + 4 E (`hw.perflevel0/1.logicalcpu`) |
| RAM | 16 777 216 КиБ = 16 ГиБ (`hw.memsize`) |
| ОС | macOS 13.7.8 (22H730) |
| Питание | AC Power, батарея 80%, «not charging» |
| Thermal | `pmset -g therm`: предупреждений нет (на момент снимка) |
| ORT | `libonnxruntime.1.23.2.dylib` (симлинк в `deps/onnxruntime/lib`) |
| Rust | stable (workspace rust-version 1.85) |
| Модели | `models/ru-v2-fast|slow`: FP32 main 288 МБ, INT8 main 72 МБ, flow 37/9.5 МБ, decoder 39/22 МБ, encoder 37 МБ, conditioner 16 МБ |
| Голос | `/Volumes/T7/Temp/models/Microsoft Brian.wav`, SHA256 `ef3f3870de15f7df32c78400a74b033d1aeebff7ddfe02f51c749a856963322f` (файл не публикуется) |
| Корпус | `tests/g69/corpus_ru_long.txt` — синтетический (220→60 предложений), **124 чанка** по production-плану, 11 904 байта, SHA256 `541ce2a917ea845d6e2ab174f1d257166739ed4f15f8915b3851fbfa8d0494f6` |
| Короткий корпус | `tests/g69/corpus_ru_short.txt`, 12 предложений, 2 366 байт, SHA256 `9b6c8c91…` |

Корпус сгенерирован детерминированно из собственных шаблонов (не чужие
тексты), поэтому может публиковаться; голос и модели — только локально.

---

## 2. Gate: почему BLOCKED

Снимки `vm_stat` / `vm.swapusage` / `kern.memorystatus_vm_pressure_level`
в этой сессии (сторонняя нагрузка, ничего не убивалось):

| Момент | free | inactive | external | pressure | swap used / free | оценка v3 |
|---|---:|---:|---:|---:|---:|---:|
| до B-final | 28 МиБ | 2.89 ГиБ | 1.99 ГиБ | 2 (warning) | 6.7 / 0.43 ГиБ | ≈0.5 ГиБ |
| после B-final | 640 МиБ | 3.0 ГиБ | 1.7 ГиБ | 2 | 6.69 / 0.47 ГиБ | ≈1.08 ГиБ |
| повторно | 38 МиБ | 3.06 ГиБ | 1.67 ГиБ | 2 | 6.77 / 0.39 ГиБ | ≈0.9 ГиБ |

Модель v3: `available = free + U/4` при warning, `U = min(inactive,
external)` (bounded-эвристика, swap не кредитуется). Admission:

- 1 Pocket FP32: требуется 2.5 ГиБ; 1 Pocket INT8: 2.1 ГиБ;
- 2 Pocket INT8: 2.8 ГиБ; 2 Pocket FP32: 3.6 ГиБ; 3–4 Pocket: 3.5–5.8 ГиБ.

При оценке 0.9–1.1 ГиБ **ни один** кейс матрицы не проходит — включая
самую лёгкую конфигурацию. Gate-прогон (без синтеза) по всем четырём
группам: `valid=true`, `fits=false` для всех 11 базовых кейсов; TSV —
`out/g69/gate_fast.tsv`, `gate_fast_int8.tsv`, `gate_slow.tsv`,
`gate_slow_int8.tsv` (артефакты, в Git не добавляются).

Реальные прогоны, выполненные ранее в G6.8 (модель допуска v2),
относятся к **другой** политике admission и не являются результатами
G6.9: под v3 они не воспроизводимы на этом стенде. Ноль покрытия нельзя
выдавать за Research READY.

**Протокол соблюдён:** пользовательские процессы не убивались/не
закрывались, swap/компрессия не отключались, `SHTORM_GUI_RAM_ASSUME_MB`/
инъекции для обхода admission не использовались, коэффициенты 1/2 и 1/4
не повышались ради тестов. Пользователю предложено вручную освободить
RAM; ответа/освобождения не последовало — ожидание не бесконечное.

---

## 3. Что уже готово (harness, отдельные коммиты)

### 3.1 Корпус

`tests/g69/corpus_ru_long.txt` — 124 чанка по production-плану
(`build_file_tasks`, max_tokens 40) ≈ 12–15 минут аудио на прогон;
`corpus_ru_short.txt` — для latency. Оба — синтетические, хеши выше.

### 3.2 Production-harness

`crates/gui/src/job.rs`, ignored-тест `real_g69_matrix`:

- реальный `execute_batch` (production-диспетчер/пул, **не** независимые
  CLI-копии), один прогон за раз;
- группы `SHTORM_G69_GROUP=fast|fast_int8|slow|slow_int8` (4 группы
  моделей/точности ТЗ §3);
- `SHTORM_G69_CONFIGS="P,W,C,T;…"` (иначе базовая матрица из 11 кейсов),
  `SHTORM_G69_REPEATS` (1 для screening, 3–5 для финалистов),
  `SHTORM_G69_WARMUP=1` (отдельный прогрев P1W1C1T4, не в матрице),
  `SHTORM_G69_CORPUS`, `SHTORM_G69_TSV`;
- `SHTORM_G69_GATE_ONLY=1` — только снимок стенда/план/admission, без
  синтеза (использован для §2);
- свежий `detect_fresh()` на каждый прогон (`with_real_measurement`);
- TSV-колонки: group, precision, P, W, C, T, repeat, status, wall_s,
  audio_s, rtf, ttfc_s, peak_tree_rss_mb, loaded_pockets, chunks_done,
  chunks_total, files_completed, admission_available_mb,
  free_at_measurement_mb, pressure, swap_used_mb, swap_free_mb, summary;
- `SKIP_RAM` пишется в TSV для не влезающих кейсов (admission не
  обходится);
- peak RSS — сэмплер дерева процессов (200 мс, `ps`); это RSS, не
  физический footprint (shared pages суммируются) — оговорка ниже.

Runner: `tools/g69_research.sh gate|run <group>|run-all`. Скрипт не
убивает процессы и не меняет системные настройки; требует ORT и голос.

---

## 4. Методика (утверждена к исполнению при разблокировке)

### 4.1 Фиксированные параметры

Fast/Slow × FP32/INT8 (4 группы); seed 42; chunking Standard;
max_tokens 40; денойз выключен; anti-repeat включён; EOS −4/5/3;
brightness 8 дБ; pause_scale 1.0; paragraph_pause 0.9; формат WAV;
один и тот же корпус и голос; один тяжёлый прогон за раз; прогрев
отдельно; порядок групп/конфигураций документируется; фоновые процессы
не убиваются, фиксируются pressure/swap/thermal до/после.

### 4.2 Матрица (адаптивный screening, не полный перебор)

База для каждого семейства/точности:

- P1W1C1 T=1,2,3,4;
- P1W2C2 T=1,2,3,4;
- P2W1C2 T=1,2,4;
- обязательные «Оптимальный» P1W2C2T4 и «Производительный» P1W4C4T1;
- лучший ранее измеренный P2W2C4T2/T4 (при наличии RAM).

Сравнение одинакового числа Pocket: 4 Pocket — P1W4, P2W2, P4W1, C4 при
T=1,2,4; 3 Pocket — P3W1 и P1W3 при T=1,2; 6 Pocket — P1W6, P2W3, P3W2,
P6W1 при T=1,2; 8 Pocket — P1W8, P2W4, P4W2, P8W1 при T=1,2. Для
лидеров — C=1,2,4,full. Тяжёлые варианты — по факту RAM; при нехватке
фиксируется SKIP, а не обход. При показаниях — T=6/8 в пределах 16.
P4W1C4T2 проверяется отдельно (IPC не считается заведомо медленнее).

### 4.3 Повторы и статистика

Screening — 1–2 повтора; финалисты/контроль — минимум 3 валидных
(лучше 5 при высокой вариативности). Медиана, min/max или IQR; неудачные
и отклонённые прогоны не скрываются (status/reason в TSV). «Лучший из
повторов» не выбирается; прогрев не входит в статистику. Thermal
throttling контролируется `pmset -g therm`; при предупреждении — пауза и
повтор с пометкой.

### 4.4 Метрики

Wall time (startup отдельно от steady synthesis), actual audio duration
по WAV (24 кГц PCM16), throughput audio_s/wall_s, RTF (end-to-end
отдельно от phase-specific), time-to-first-chunk, загрузка модели,
CPU utilization, peak RSS дерева (с оговоркой shared pages), swap delta,
memory pressure, thermal state, p95 latency чанка (из логов чанков),
reordering stalls (если доступно). **Пиковый физический footprint**
(compressed/physical footprint, а не сумма RSS) — обязательное измерение
при доступных ресурсах; текущий harness даёт RSS-оценку и должен быть
дополнен `footprint`/`vmmap`-сэмплом на пике. Денойз DPDFNet и
FFmpeg-энкодинг измеряются отдельным согласованным scope (не входят в
основную матрицу, чтобы не смешивать RTF).

---

## 5. Условия разблокировки и команды

Проверка состояния (без синтеза):

```bash
cd /Volumes/T7/Zcode/PocketTTS-GUI-Rust-Mac
./tools/g69_research.sh gate
# смотреть: pressure, free_at_measurement, available и fits по кейсам
```

Ориентиры (модель v3): для 1 Pocket INT8 нужно `available ≥ 2.1 ГиБ`,
для 2 Pocket INT8 — `≥ 2.8 ГиБ`, для 2 Pocket FP32 — `≥ 3.6 ГиБ`. При
warning (U/4) это требует `free` примерно ≥1.6 / ≥2.3 / ≥3.1 ГиБ
соответственно; при normal (U/2) — примерно вдвое меньше. Освободить
память можно только вручную (закрыть лишние приложения); скрипт этого не
делает.

После разблокировки — строго по порядку:

```bash
# 1) финальная база: R1 и P/W/C parity (P1 и P>1)
export ORT_DYLIB_PATH="$PWD/deps/onnxruntime/lib/libonnxruntime.dylib"
export SHTORM_TEST_VOICE="/Volumes/T7/Temp/models/Microsoft Brian.wav"
cargo test -p pockettts-gui-rust --release --lib real_g68_char_rules_parity_p1_p2 \
  -- --ignored --nocapture --test-threads=1
cargo test -p pockettts-gui-rust --release --lib real_g68_parity_pwc_int8 \
  -- --ignored --nocapture --test-threads=1
cargo test -p pockettts-gui-rust --release --lib real_g68_parity_pwc_fp32 \
  -- --ignored --nocapture --test-threads=1

# 2) контрольная малая конфигурация + screening по группам
SHTORM_G69_WARMUP=1 ./tools/g69_research.sh run fast_int8
./tools/g69_research.sh run-all

# 3) финалисты: 3–5 повторов (пример)
SHTORM_G69_REPEATS=3 SHTORM_G69_CONFIGS="1,2,2,4;2,1,2,4;1,4,4,1;2,2,4,2" \
  ./tools/g69_research.sh run fast
```

Каждый прогон пишет строку в `out/g69/results.tsv`; сводка/медианы —
`docs/G69_M1_PARALLEL_RESEARCH.md` после фактических данных.

---

## 6. Что остаётся для RESEARCH READY (checkpoint C)

- [ ] Реальные 4 группы (Fast/Slow × FP32/INT8) на одном корпусе.
- [ ] R1 + P/W/C parity (P1 и P>1) на финальной базе при фактическом
      admission.
- [ ] Базовая матрица + топологии одинакового числа Pocket (3/4/6/8);
      C=1,2,4/full для лидеров; T=6/8 при показаниях.
- [ ] Обязательные «Оптимальный»/«Производительный» и P4W1C4T2.
- [ ] Медианы/разброс, rejected/SKIP с причинами, thermal/pressure/swap
      до/после.
- [ ] **Пиковый физический footprint** INT8/FP32 (не только RSS),
      startup, denoise/FFmpeg в согласованном scope, накладные расходы
      P/W.
- [ ] TSV со всеми валидными/отклонёнными конфигурациями, Pareto
      speed/RAM/latency, рекомендации профилей (без изменения production
      политики до G6.10).
- [ ] Если на свободном Mac v3 систематически отказывает разумным
      конфигурациям — это usability-blocker: опубликовать снимки и
      предложение калибровки RAM admission (коэффициенты 1/2, 1/4 пока
      не обоснованы экспериментально), не менять политику без
      согласования.

**Ограничения:** результатов G6.9 пока нет (0 прогонов); числа G6.8
(v1/v2) не переносятся; RSS ≠ физический footprint; thermal-контроль
автоматизирован частично (`pmset -g therm` — снимок); Windows-стенд не
используется; переносить количественные выводы M1 на M5 нельзя.

---

## 7. Следующее действие

G6.9 остаётся **BLOCKED — RAM** до ручного освобождения памяти или
предоставления другого стенда. G6.10 не начинать; PR не сливать.
После разблокировки выполнить §5 и опубликовать `G6.9 RESEARCH READY —
checkpoint C` с фактическими TSV/SHA/медианами; при повторной
недостаточности ресурсов — снова BLOCKED с обновлённой диагностикой.
