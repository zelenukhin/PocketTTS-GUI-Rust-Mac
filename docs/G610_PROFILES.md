# G6.10 — профили «Оптимальный» и «Производительный»

**Статус: READY — checkpoint D (G6.10).** G6.9 принят
(checkpoint C), разрешён G6.10. PR #1, ветка
`task/g68-review-g69-research-g610-profiles`.

## 1. Требования, которые реализуются

- Профиль — НАМЕРЕНИЕ пользователя (`Optimal`/`Productive`/`Custom`), а не
  угадывание по паре P/W; ручная правка → `Custom`.
- Решение о профилях — по matched-сериям: одинаковые model/text/seed/
  settings, общие sampling/monitor условия, перемешанные блоки, минимум
  3 валидных повтора на кандидата (максимум 5 при необходимости), свежий
  admission, честный SKIP без обхода RAM.
- Порог практической значимости — ≥10% медианной throughput при
  отсутствии противоречий в повторах; при близких результатах — более
  простой P=1, меньше Pocket и меньше T при сходной скорости/TTFC.
- `Productive` может совпасть с `Optimal`, если данных/ресурсов
  недостаточно; известный медленный T=1 не сохраняется искусственно.
- Учитывать модель/точность (Fast/Slow, FP32/INT8), N и RAM; для
  неизмеренных CPU — явная консервативная экстраполяция, не обещание
  оптимальности.
- Единая pure-функция выбора; target/effective и причины RAM/CPU видны
  в GUI; сохранённые ручные настройки не переписываются; старые JSON
  мигрируют без потери смысла.
- Не пересчитывать профиль каждый кадр/во время job, не переключать
  точность, не запускать benchmark при старте.

## 2. Метод matched-серий

`tools/g610_matched.py`:
- один кейс — один процесс production `execute_batch`;
- очередь — перемешанные блоки: каждый replicate содержит каждого
  кандидата ровно один раз; sequence/replicate пишутся в TSV;
- `sampling=speed` — footprint sampling выключен у ВСЕХ; память —
  отдельная серия `sampling=memory` (footprint включён у всех);
- строгая валидность: `status=Завершено`, совпадение конфигурации,
  `chunks_done==chunks_total`, `files_completed≥1`, `audio_s>0`;
  SKIP_RAM повторяется ограниченно, прочие ошибки не маскируются;
- метаданные: session, cohort, sequence, replicate, sampling, parser
  version, git head, policy, attempt, timestamps, expected config;
- RAM admission — production v4, без env/injection-обхода.

Стенд: MacBook Air M1, 8 логических CPU, 16 ГиБ, macOS 13.7.8, ORT
1.23.2, CPU. Корпус `tests/g69/corpus_ru_long.txt` (124 чанка, SHA
`541ce2a9…`), голос `Microsoft Brian.wav` (SHA `ef3f3870…`), seed 42,
max_tokens 40, WAV, denoise off. Короткий корпус —
`tests/g69/corpus_ru_short.txt` (SHA `9b6c8c91…`).

Ограничение стенда: фоновая память сторонних приложений колебала оценку
доступной RAM от ≈2.1 до ≈5.5 ГиБ. Кандидаты, не прошедшие admission,
записаны как SKIP_RAM; окно не «выжидалось» бесконечно и не обходилось.

## 3. Matched-результаты

### 3.1 Fast INT8

**1 Pocket, T3/T4 (низкая RAM):**

| Конфигурация | n | RTF median | min–max | throughput | TTFC med, c | RSS med, МиБ |
|---|---:|---:|---|---:|---:|---:|
| P1W1C1T3 | 3 | 0.2362 | 0.2303–0.2873 | 4.233 | 2.56 | 1186 |
| P1W1C1T4 | 3 | 0.2732 | 0.2375–0.2910 | 3.660 | 3.65 | 1206 |

T3 быстрее T4: RTF −13.5%, throughput +15.6% по медиане; в трёх
парных блоках T3 не хуже T4 (0.2873/0.2910, 0.2303/0.2732,
0.2362/0.2375) и даёт TTFC −30%.

**2 Pocket (Optimal-кандидаты) и 4 Pocket (Productive-кандидаты):**

| Конфигурация | n | RTF median | min–max | throughput | TTFC med, c | RSS med, МиБ |
|---|---:|---:|---|---:|---:|---:|
| P1W2C2T3 (Optimal) | 3 | 0.1830 | 0.1814–0.1846 | 5.465 | 4.02 | 1881 |
| P1W2C2T4 | 3 | 0.1818 | 0.1815–0.1868 | 5.500 | 4.11 | 1906 |
| P1W4C4T2 (Productive) | 3 | 0.1605 | 0.1527–0.1609 | 6.232 | 7.55 | 2312 |
| P1W3C3T2 | 3 | 0.1742 | 0.1713–0.1846 | 5.740 | 6.11 | 2271 |
| P1W4C4T1 | 3 | 0.1807 | 0.1744–0.2051 | 5.533 | 9.38 | 2380 |
| P1W4C4T4 | 3 | 0.1659 | 0.1569–0.1661 | 6.027 | 7.68 | 2400 |
| P2W2C4T1 | 3 | 0.1803 | 0.1796–0.2181 | 5.547 | 8.51 | 2843 |
| P1W2C2T4 (контроль в Productive-когорте) | 3 | 0.1991 | 0.1842–0.2256 | 5.024 | 4.00 | 1839 |

Строки P1W2C2T3/T4 и P1W4C4T2 — focused cohort; остальные 3P/4P/P2W2
и контроль P1W2C2T4 0.1991 — Productive cohort. Сравнение 4P/T2 с
2P/T4 (0.1742/0.1991) — внутри Productive-когорты; сравнение 4P/T2 с
2P/T3 (0.1605/0.1830) — внутри focused cohort.

- **Productive:** P1W4C4T2 даёт **throughput +14.0%** (RTF −12.3%) к
  P1W2C2T3 по медиане (0.1605 против 0.1830), и выигрывает во всех трёх
  перемешанных блоках
  (0.1605/0.1846, 0.1609/0.1814, 0.1527/0.1830). Это выше порога 10%,
  поэтому профили различаются. Плата: RSS +431 МиБ и TTFC ≈7.6 c против
  ≈4.0 c у 2 Pocket — приемлемо для «Производительного» (пакетная
  обработка), но хуже для отзывчивости.
- **Optimal T:** при 2 Pocket T3 и T4 статистически неразличимы
  (0.1830 против 0.1818, диапазоны пересекаются, 1P T3 лучше на 13.5%);
  выбран T3 как меньший CPU-бюджет (C×T=6 против 8) при сходной
  скорости.
- **Productive T:** при 4 Pocket T4 быстрее T2 на 4.8% (0.1659 против
  0.1742) — ниже порога 10%; выбран T2 как меньший CPU-бюджет
  (C×T=8 = N) и с сопоставимым TTFC.
- P2W2C4T1 не даёт преимущества над P=1 при большем RSS; P>1 в
  автоматические профили не выбран.

### 3.2 Fast FP32

**1 Pocket (низкая RAM):**

| Конфигурация | n | RTF median | min–max | throughput | TTFC med, c | RSS med, МиБ |
|---|---:|---:|---|---:|---:|---:|
| P1W1C1T2 | 3 | 0.3603 | 0.3413–0.3991 | 2.775 | 3.46 | 1391 |
| P1W1C1T4 | 3 | 0.3444 | 0.3414–0.3709 | 2.903 | 3.09 | 1312 |

**2 Pocket:**

| Конфигурация | n | RTF median | min–max | throughput | TTFC med, c | RSS med, МиБ |
|---|---:|---:|---|---:|---:|---:|
| P1W2C2T2 (Optimal) | 3 | 0.3679 | 0.3352–0.5058 | 2.718 | 5.94 | 2134 |
| P1W2C2T3 | 3 | 0.3827 | 0.3627–0.3926 | 2.613 | 6.17 | 2051 |
| P1W2C2T4 | 3 | 0.3676 | 0.3359–0.4226 | 2.721 | 8.07 | 2040 |

- При 2 Pocket T2 и T4 по throughput неразличимы (0.3679 против
  0.3676), но T2 даёт TTFC 5.94 c против 8.07 c и меньший CPU
  (3.0 против 3.7 долей ядер). T3 медленнее (0.3827). Выбран **T2**:
  цель профиля — W2, и на ней T2 лучше по TTFC/CPU при равной скорости.
- При 1 Pocket T4 быстрее T2 на 4.6% (0.3444 против 0.3603) и TTFC
  3.09 против 3.46 c; это ниже порога 10% и относится только к
  RAM-фолбэку W1; целевая конфигурация — W2/T2.
- **Productive:** P1W3C3T2 (требует ≈4.8 ГиБ) и P1W4C4T1/T2/T4
  (≈5.9 ГиБ) в измеренных окнах (≈4.2 ГиБ) получили SKIP_RAM; matched
  данных о преимуществе ≥10% нет → на N=8 Productive=Optimal
  (P1W2C2T2). Для N>8 действует формула W_prod (экстраполяция).

### 3.3 Slow FP32/INT8

### Slow FP32

| Конфигурация | n | RTF median | min–max | throughput | TTFC med, c | RSS med, МиБ |
|---|---:|---:|---|---:|---:|---:|
| P1W1C1T4 (Optimal) | 3 | 0.3942 | 0.3834–0.4072 | 2.537 | 3.34 | 1671 |
| P1W2C2T2 | 3 | 0.3868 | 0.3394–0.4757 | 2.586 | 5.94 | 2324 |
| P1W2C2T4 | 2 | 0.3599 | 0.3585–0.3614 | 2.778 | 6.22 | 2281 |

- 2P/T4 даёт throughput +9.5% (RTF −8.7%) к 1P/T4 — ниже порога 10%;
  третий повтор получил SKIP_RAM, а TTFC хуже вдвое (6.22 против
  3.34 c) при RSS +610 МиБ. 2P/T2 шумный (0.339–0.476).
- По согласованному tie-breaker (близкая скорость → меньше Pocket,
  RAM, TTFC) выбран **P1W1C1T4**; старый P1W2C2T4 не имеет убедительного
  преимущества ≥10%. Productive=Optimal.

### Slow INT8

| Конфигурация | n | RTF median | min–max | throughput | TTFC med, c | RSS med, МиБ |
|---|---:|---:|---|---:|---:|---:|
| P1W1C1T4 | 3 | 0.2446 | 0.2403–0.2985 | 4.088 | 2.44 | 1541 |
| P1W2C2T2 | 3 | 0.1814 | 0.1637–0.1931 | 5.514 | 3.95 | 2061 |
| P1W2C2T4 (Optimal) | 3 | 0.1816 | 0.1662–0.1821 | 5.506 | 3.69 | 2164 |

- 2 Pocket быстрее 1 Pocket на **34.7%** (0.1816 против 0.2446) —
  убедительное преимущество; выбран P1W2C2T4 (старый Optimal
  подтверждён).
- T2 и T4 по throughput равны (0.1814/0.1816), но T4 даёт TTFC 3.69
  против 3.95 c и более узкий разброс; выбран T4. Productive=Optimal
  (4P Slow matched нет).

### 3.4 SKIP и границы admission

Все 31 SKIP в `docs/G610_MATCHED.tsv` (27 в длинных сериях + 3 short 4P
+ 1 memory 4P) — отказы RAM admission, не ошибки синтеза:
- Fast INT8 2P T2/T3/T4: 18 SKIP в двух сериях при окнах ≈2.1–2.85 ГиБ;
  позже, при окне ≈4.2 ГиБ, те же 2P-конфигурации и 4P прошли.
- Fast FP32 P1W2C2T4: SKIP при окне ≈2.2 ГиБ; позже 2P T2/T3/T4
  прошли при ≈4.2 ГиБ. FP32 3P/4P (≈4.8/5.9 ГиБ) повторно SKIP при
  ≈4.2 ГиБ — в измеренных окнах не допускались.
- Fast INT8 P1W4C4T1: один SKIP при низком окне; позже три валидных
  повтора в Productive-когорте.
- Slow FP32 P1W2C2T4: третий повтор SKIP (итог n=2).
- 6P/8P (G6.9) остаются SKIP; в G6.10 не повторялись.

Повторные попытки ограничены (2–3 на кейс), окно RAM не «выжидалось»
бесконечно; `SHTORM_GUI_RAM_ASSUME_MB`/инъекции для обхода не
использовались. Все успешные строки имеют `valid=1`, полные 124/124
чанка и завершённый файл.

### 3.5 Короткий корпус и физическая память

**Короткий корпус, Fast INT8 Optimal (P1W2C2T3):** 25 чанков,
аудио 83.45 c, wall 11.53 c, TTFC 2.64 c, RTF 0.1382 (n=3).
Productive P1W4C4T2 на коротком корпусе трижды получил SKIP_RAM при
низком окне (нужно ≈4.3 ГиБ); короткая latency Productive — N/A,
сравнение профилей сделано на длинном корпусе.

**Отдельная memory-серия** (`sampling=memory`, footprint sampling
включён у ВСЕХ, по 1 прогону; RTF здесь не используется для выбора):

| Профиль | Конфигурация | baseline | peak | incremental | RSS | admission |
|---|---|---:|---:|---:|---:|---|
| Fast INT8 Optimal | P1W2C2T3 | 75 | 692 | 617 | 1974 | 3971 |
| Fast INT8 Productive | P1W4C4T2 | — | N/A | N/A | — | 4244 < 4300 → SKIP |
| Fast FP32 Optimal | P1W2C2T2 | 291 | 1410 | 1119 | 2192 | 4261 |
| Slow FP32 Optimal | P1W1C1T4 | 291 | 516 | 225 | 1698 | 4510 |
| Slow INT8 Optimal | P1W2C2T4 | 75 | 1190 | 1115 | 1839 | 3289 |

Семантика: `peak` — сумма per-process lifetime peaks (верхняя оценка,
не обязательно одновременный пик дерева); `incremental = peak −
baseline`; RSS — сумма по дереву и не равен physical footprint.
Отсутствующий замер — N/A, не 0. Старые G6.9-footprint (другой парсер/
когорта) с этими числами не смешиваются. RAM-оценки 1100/700 МиБ и
резерв 1500 МиБ не менялись.

## 4. Итоговый алгоритм

`ParallelSettings::select_preset(profile, model, caps)` — чистая функция
(без I/O, кроме переданных caps), единая для GUI/тестов.

Целевые значения (до RAM-ограничения), P=1:
- `W_opt = clamp(floor(N/4), 1, 4)`;
- `W_prod = max(W_opt, clamp(floor(N/2), 1, 4))`;
- `C = W`;
- Fast FP32 Optimal: на измеренном N=8 — `T=2` (при 2 Pocket
  throughput равен T4: 0.3679 против 0.3676, но TTFC 5.94 против
  8.07 c и CPU 3.0 против 3.7; 1P-фолбэк T2 уступает T4 4.6%, ниже
  порога 10%); для N≠8 — `T=clamp(N,1,4)` (экстраполяция);
- Fast INT8 Optimal: `T=clamp(N,1,3)` (1P T3 на 13.5% быстрее T4;
  на 2P T3≈T4 при меньшем CPU-бюджете);
- Slow FP32/Custom Optimal: на измеренном N=8 — `W=1/T=4` (2P/T4
  throughput +9.5% <10%, но TTFC вдвое хуже и RSS +610 МиБ); для
  остальных N — `W=min(W_opt,2)`, `T=clamp(N,1,4)`;
- Slow INT8 Optimal: на измеренном N=8 — `W=2/T=4` (+34.7% против
  1P/T4; T2≈T4 по throughput, но T4 лучше по TTFC/разбросу); для
  остальных N — `W=min(W_opt,2)`, `T=clamp(N,1,4)`;
- Productive T:
  - Fast INT8: `T=clamp(floor(N/W_prod),1,3)`; на N=8 это W=4/T=2
    (matched: throughput +14% против 2P/T3, RTF −12.3%, 3/3 блока);
  - Fast FP32: на N=8 — Productive=Optimal (P1W2C2T2), т.к. 3P/4P
    FP32 не допускались в измеренных окнах и matched-преимущества
    ≥10% нет; для N≠8 — `W_prod`, `T=clamp(floor(N/W_prod),1,4)`;
  - Slow FP32/INT8/Custom: Productive=Optimal (4P Slow matched нет).

Измеренные исключения явно перечислены выше; всё остальное — формулы
и консервативная экстраполяция, не обещание оптимальности на другом
CPU.

RAM:
- `fit = (available_ram_mb − 1500) / ram_per_pocket_mb(precision)`;
- `effective_w = min(target_w, CPU-предел, fit)`; `settings` — эффективная
  конфигурация, `target` — цель;
- если `fit=0`, `available=false` (даже 1 Pocket не помещается), профиль
  не объявляется доступным; запуск всё равно делает fresh preflight;
- причины RAM/CPU и target/effective показываются в GUI; сохранённые
  значения не меняются молча.

Профиль как намерение:
- при ручной правке любого P/W/C/T → `Custom`;
- старый JSON без ключа `profile` мигрирует по старым canonical tuple
  (Optimal 1×2/C2/T4; Productive 1×4/C4/T1; иначе Custom); явный
  `profile` авторитетен;
- смена модели/точности пересчитывает ЦЕЛЬ активного авто-профиля (не
  Custom) один раз, без RAM-урезания; RAM проверит запуск;
- `detect_profile` заменён на legacy-only `legacy_profile_for_tuple`.

## 5. Целевые tuple для N=8/10/15/18/32/64

| N | Fast FP32 Opt | Fast FP32 Prod | Fast INT8 Opt | Fast INT8 Prod | Slow FP32 Opt | Slow FP32 Prod | Slow INT8 Opt | Slow INT8 Prod |
|---:|---|---|---|---|---|---|---|---|
| 8 (real M1) | P1W2C2T2 | P1W2C2T2 | P1W2C2T3 | P1W4C4T2 | P1W1C1T4 | P1W1C1T4 | P1W2C2T4 | P1W2C2T4 |
| 10 (injected) | P1W2C2T4 | P1W4C4T2 | P1W2C2T3 | P1W4C4T2 | P1W2C2T4 | P1W2C2T4 | P1W2C2T4 | P1W2C2T4 |
| 15 (injected) | P1W3C3T4 | P1W4C4T3 | P1W3C3T3 | P1W4C4T3 | P1W2C2T4 | P1W2C2T4 | P1W2C2T4 | P1W2C2T4 |
| 18 (injected) | P1W4C4T4 | P1W4C4T4 | P1W4C4T3 | P1W4C4T3 | P1W2C2T4 | P1W2C2T4 | P1W2C2T4 | P1W2C2T4 |
| 32 (injected) | P1W4C4T4 | P1W4C4T4 | P1W4C4T3 | P1W4C4T3 | P1W2C2T4 | P1W2C2T4 | P1W2C2T4 | P1W2C2T4 |
| 64 (injected) | P1W4C4T4 | P1W4C4T4 | P1W4C4T3 | P1W4C4T3 | P1W2C2T4 | P1W2C2T4 | P1W2C2T4 | P1W2C2T4 |

N=8 — реальные matched-данные M1. N≠8 — только формулы на подставных
caps (`HardwareCapabilities::new`), не измерения; количественный перенос
на M5/другие CPU запрещён. Исключения измеренного N=8 (FP32 T2,
Slow W1) явно не экстраполируются на соседние N; для N≠8 действуют
общие формулы. C=W; P=1; значения до RAM-ограничения.

## 6. Старые и новые профили (N=8, 16 ГиБ, цель)

| Модель/точность | Старый Optimal | Новый Optimal (N=8) | Старый Productive | Новый Productive (N=8) | Причина |
|---|---|---|---|---|---|
| Fast FP32 | P1W2C2T4 | **P1W2C2T2** | P1W4C4T1 | **P1W2C2T2** (=Optimal) | T2: равный throughput 2P, TTFC 5.94 против 8.07 c, CPU ниже; 3P/4P FP32 SKIP (≈4.8/5.9 ГиБ), ≥10% преимущества нет |
| Fast INT8 | P1W2C2T4 | **P1W2C2T3** | P1W4C4T1 | **P1W4C4T2** | T3: 1P +13.5%, 2P равенство при меньшем CPU; Productive: throughput +14% к 2P/T3 в 3/3 блоках |
| Slow FP32 | P1W2C2T4 | **P1W1C1T4** | P1W4C4T1 | **P1W1C1T4** (=Optimal) | 2P/T4 throughput +9.5% <10% при TTFC вдвое хуже и RSS +610 МиБ; Productive=Optimal |
| Slow INT8 | P1W2C2T4 | **P1W2C2T4** | P1W4C4T1 | **P1W2C2T4** (=Optimal) | 2P/T4 +34.7% против 1P; T4 лучше T2 по TTFC/разбросу; Productive=Optimal |
| Custom ONNX | P1W2C2T4 | **P1W1C1T4** | P1W4C4T1 | **P1W1C1T4** (=Optimal) | неизвестная модель/точность — консервативно |

Старые tuple — исторические значения G6.6/G6.8; они не объявляются
измеренными под новую модель. Новые tuple — цель при N=8 и достаточной
RAM; эффективные значения могут быть ниже по RAM (см. §4).

## 7. Тесты и регрессия

- **Pure rules** (`g610_profile_selection_rules`): FP32/INT8/Slow/Custom,
  target/effective, RAM boundary 3 ГиБ, RAM unknown (fallback), «даже 1
  Pocket не помещается» → `available=false`, N=8/10/15/18/32, Fast INT8
  Productive T≤3, старые canonical tuple → legacy-профиль.
- **Миграция** (`g610_legacy_profile_migration`): JSON без `profile` с
  tuple 1×4/C4/T1 → Productive; неканонический tuple → Custom без
  переписывания P/W/C/T; явный `profile` авторитетен.
- **Смена модели** (`g610_model_change_reapplies_target`): активный
  авто-профиль пересчитывает цель; Custom и повторная смена той же
  модели не трогаются.
- **GUI/settings**: существующие round-trip/load/save/unknown-keys и
  ручная правка → Custom; новых полей/формата JSON нет.
- `cargo fmt --check` — чисто; `cargo clippy --all-targets` — 0
  предупреждений; `cargo test --workspace` — **363 passed / 0 failed /
  22 ignored** (debug); release — те же 363/0/22; `cargo build
  --release` — успешно.
- Найден и исправлен race в chunkpipe: ошибка воркера прошлого файла
  могла ложно пометить Failed следующий файл. `busy` теперь хранит
  `(pos, index)`, а `ChunkFailed` сразу снимает `ready/alive` с
  терминального воркера. Стресс после фикса: 8/8 полных release-прогонов
  и 3/3 debug — зелёные (до фикса 4/8 release падали на этом E2E).
- **Production parity** при T=2/seed 42: INT8 P1W2C2T2 — 734 924
  байта, SHA `ec371975…`; FP32 P1W2C2T2 — 702 764 байта, SHA
  `bb2991fa…` — те же значения, что в G6.9 v4. P2W2C2T2 в этом окне
  получил SKIP_RAM (нужно ≈4.2/5.8 ГиБ); P1↔P>1-паритет подтверждён
  в G6.9, код синтеза в G6.10 не менялся (только пресеты/GUI).
- CLI smoke (короткий текст, 1 чанк): два прогона SHA256
  `49a8ad381da4579ecc68f19ba70287f88d1eb62265c31dcee4ec5a1ecaf07c99`
  — совпадает с G6.9-эталоном; семантика синтеза не менялась.

## 8. Ограничения

- Длинные серии: 69 валидных matched-строк и 27 SKIP; short+memory
  добавляют 7 валидных и 4 SKIP — итого 76/31 (плюс 1 warmup вне
  матрицы). n=3 у большинства кандидатов, Slow FP32 P1W2C2T4 — n=2
  (третий повтор SKIP). До 5 повторов не расширялось: эффекты либо
  превышали 10% в 3/3 блоках, либо упирались в admission.
- Fast FP32 Productive=Optimal на N=8 — ограниченное доказательство:
  3P/4P FP32 (≈4.8/5.9 ГиБ) в измеренных окнах не допускались. Для
  N>8 W_prod/T-формула — экстраполяция; на M5 не проверялась.
- Fast FP32 Optimal T2: при 2P один выброс 0.5058 (медиана 0.3679
  равна T4 0.3676), TTFC/CPU лучше; при 1P T4 быстрее на 4.6%. Решение
  — tie-breaker, а не статистическая значимость.
- Slow FP32 2P/T4: n=2, throughput +9.5% <10%, TTFC вдвое хуже;
  выбран 1P/T4.
  Slow INT8 2P/T4: n=3, +34.7%; T4 выбран по TTFC/разбросу при
  равном throughput с T2.
- Short-corpus Productive 4P и memory 4P — SKIP_RAM при окнах
  ≈3.9–4.24 ГиБ; физический footprint 4P Productive — N/A, старые
  G6.9-значения не подмешивались.
- Один стенд M1/8 логических CPU/16 ГиБ; фоновая память сторонних
  приложений колебала окно ≈2.1–4.5 ГиБ, thermal — без лабораторного
  контроля. M5/другие CPU не измерялись; количественный перенос
  запрещён. Denoise/FFmpeg-форматы в G6.10 не пересматривались.
- `git_head` измерений — `517eed2`; последующие изменения — только
  пресеты/UI/тесты. Синтез, чанкование, seed и форматы не менялись;
  parity P1 и CLI smoke это подтверждают.
- В Git — только исходники, отчёт и компактные matched TSV; аудио,
  модели и большие логи не коммитятся.

## 9. Воспроизведение

```bash
export ORT_DYLIB_PATH="$PWD/deps/onnxruntime/lib/libonnxruntime.dylib"
export SHTORM_TEST_VOICE="/Volumes/T7/Temp/models/Microsoft Brian.wav"
python3 tools/g610_matched.py --group fast_int8 \
  --configs "1,2,2,3;1,2,2,4;1,4,4,2" --reps 3 \
  --session g610h --cohort fast_int8_optimal_2p \
  --tsv out/g610/fast_int8_optimal_2p.tsv \
  --failures out/g610/failures.tsv
```

Полные matched-строки — `docs/G610_MATCHED.tsv`; сводки — в таблицах
выше. Артефакты `out/g610/*` в Git не коммитятся.
