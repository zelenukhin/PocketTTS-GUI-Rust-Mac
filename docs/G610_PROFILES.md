# G6.10 — профили «Оптимальный» и «Производительный»

> **Уточнение PR №3 («RAM ADVISORY HOTFIX», 2026-11-29).** Отчёт ниже —
> историческая запись этапа G6.10. Два его положения отменены:
> 1) **Урезание цели профиля по оценке RAM** (разделы §4 «RAM: fit…»,
>    «Productive fallback (D2)», `available=false`, «effective Optimal»)
>    удалено: цель зависит только от N, модели и точности; RAM —
>    предупреждение, не запрет.
> 2) **`SKIP_RAM` по `!fits`** (§2, §3.4) — пропуск кандидатов по
>    эвристической оценке доступной памяти, которая при обычной фоновой
>    нагрузке систематически занижена. Поэтому «Fast FP32 N=8:
>    Productive=Optimal» был следствием непрошедших допуск кандидатов
>    (3P/4P), а не доказанным отсутствием выигрыша. Повторное исследование
>    без этого ограничения и действующая цель Fast FP32 Productive —
>    `docs/RAM_ADVISORY_HOTFIX.md`.
> 3) **Порог «≥10% иначе Productive=Optimal» отменён PR №5**
>    («Productive — максимум измеренной throughput», 2026-11-29): профиль
>    выбирает максимальную медианную throughput длинного корпуса, даже
>    если выигрыш небольшой, а RSS/TTFC выше. Действующие цели и
>    доказательства — `docs/PRODUCTIVE_MAX_THROUGHPUT.md`; таблицы ниже
>    остаются измерениями своих условий, но их выводы о равенстве
>    профилей относятся к старой политике.
> Остальные результаты (matched-таблицы, формулы, legacy-миграция) остаются
> в силе как измерения своих условий.

**Статус: READY — checkpoint D recheck (G6.10).** G6.9 принят
(checkpoint C), разрешён G6.10; D1–D3 и D-final закрыты. PR #1, ветка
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
| P1W4C4T2 (Productive, focused) | 3 | 0.1605 | 0.1527–0.1609 | 6.232 | 7.55 | 2312 |
| P1W4C4T2 (Productive cohort) | 3 | 0.1742 | 0.1629–0.1757 | 5.740 | 8.21 | 2409 |
| P1W3C3T2 | 3 | 0.1742 | 0.1713–0.1846 | 5.740 | 6.11 | 2271 |
| P1W4C4T1 | 3 | 0.1807 | 0.1744–0.2051 | 5.533 | 9.38 | 2380 |
| P1W4C4T4 | 3 | 0.1659 | 0.1569–0.1661 | 6.027 | 7.68 | 2400 |
| P2W2C4T1 | 3 | 0.1803 | 0.1796–0.2181 | 5.547 | 8.51 | 2843 |
| P1W2C2T4 (контроль в Productive-когорте) | 3 | 0.1991 | 0.1842–0.2256 | 5.024 | 4.00 | 1839 |

Строки P1W2C2T3/T4 и P1W4C4T2(focused) — focused cohort; остальные
3P/4P/P2W2, P1W4C4T2(Productive cohort) и контроль P1W2C2T4 0.1991 —
Productive cohort. В Productive-когорте 4P/T2 = 0.1742 (не 0.1605),
3P/T2 = 0.1742, 2P/T4 = 0.1991; 4P/T2 быстрее 2P/T4 на ≈12.5% по
RTF, но 3P/T2 имеет ту же медиану. В focused cohort 4P/T2 = 0.1605,
2P/T3 = 0.1830; именно это сравнение используется для профиля.
Сравнивать значения между когортами как один эксперимент нельзя.

- **Productive:** P1W4C4T2 даёт **throughput +14.0%** (RTF −12.3%) к
  P1W2C2T3 по медиане (0.1605 против 0.1830), и выигрывает во всех трёх
  перемешанных блоках
  (0.1605/0.1846, 0.1609/0.1814, 0.1527/0.1830). Это выше порога 10%,
  поэтому профили различаются. Плата: RSS +431 МиБ и TTFC ≈7.6 c против
  ≈4.0 c у 2 Pocket — приемлемо для «Производительного» (пакетная
  обработка), но хуже для отзывчивости.
- **Optimal T:** при 2 Pocket медианы T3 и T4 близки (0.1830 против
  0.1818), статистический тест не проводился; 1P T3 лучше на 13.5%.
  Выбран T3 как меньший CPU-бюджет (C×T=6 против 8) при сходной
  скорости.
- **Productive T:** при 4 Pocket медианы T4 и T2 близки (0.1659 против
  0.1742, разница 4.8% по RTF, ниже порога); статистический тест не
  проводился. Выбран T2 как меньший CPU-бюджет (C×T=8 = N).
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

**D3: совместный блок W1/T4 vs W2/T2** (3 повтора, перемешанные
одинаковые условия):

| Конфигурация | n | RTF median | min–max | throughput | TTFC med, c | RSS med, МиБ |
|---|---:|---:|---|---:|---:|---:|
| P1W1C1T4 | 3 | 0.2944 | 0.2922–0.2972 | 3.397 | 2.69 | 1413 |
| P1W2C2T2 (Optimal) | 3 | 0.2399 | 0.2364–0.2443 | 4.169 | 4.38 | 2264 |

- W2/T2 даёт **throughput +22.7%** (RTF −18.5%) к W1/T4 — это
  убедительное преимущество ≥10%, поэтому выбран **W2/T2**, несмотря
  на больший RSS/TTFC. Прямой D3-блок закрывает вопрос W1 vs W2,
  который нельзя было решить сравнением разных когорт.
- При 2 Pocket T2 и T4 медианы близки (0.3679 против 0.3676), но T2
  даёт TTFC 5.94 c против 8.07 c и меньший CPU (3.0 против 3.7 долей
  ядер). T3 медленнее (0.3827). Выбран **T2**; статистический тест
  T2/T4 не проводился, различие по throughput меньше порога.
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
- Fast FP32 Optimal: на N=8 — `W=2/T=2`; D3-блок W2/T2 против W1/T4
  дал throughput +22.7% (RTF −18.5%), убедительно ≥10%, поэтому W2
  оставлен. Внутри W2 медианы T2/T4 близки (0.3679/0.3676), T2 лучше
  по TTFC/CPU; 1P-фолбэк T2 уступает T4 4.6% (<10%). Для N≠8 —
  `T=clamp(N,1,4)` (экстраполяция);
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
- **Productive fallback (D2):** если целевой Productive урезан по
  RAM/CPU, `settings` = effective Optimal (с его W/T), `profile`
  остаётся Productive, `target` Productive сохраняется в диагностике;
  промежуточный W/T не применяется без доказанного преимущества.
  Пример N=8 Fast INT8: fit=1/2/3 → Optimal W1/2/2-T3; fit≥4 → W4/T2;
- если `fit=0`, `available=false` (даже 1 Pocket не помещается), профиль
  не объявляется доступным; запуск всё равно делает fresh preflight;
- причины RAM/CPU и target/effective показываются в GUI; сохранённые
  значения не меняются молча.

Профиль как намерение:
- при ручной правке любого P/W/C/T → `Custom`;
- старый JSON без ключа `profile` мигрирует по старым canonical tuple
  (Optimal 1×2/C2/T4; Productive 1×4/C4/T1; иначе Custom); явный
  `profile` авторитетен;
- первый запуск без конфига (FirstRun) один раз применяет
  `select_preset(Optimal, model, caps)` с effective-значениями и
  диагностикой target/effective; дефолтная модель Slow получает W1/T4,
  Fast FP32 — W2/T2; выбор сохраняется штатным автосейвом;
- сохранённый JSON не мигрируется молча: старый авто-профиль получает
  подсказку нажать профиль; unreadable config не перезаписывается;
- смена модели/точности применяет effective `settings` (как нажатие
  профиля), включая Productive-fallback, один раз; Custom неизменен;
  RAM между кадрами/во время job автоматически не пересчитывается;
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

N=8 — matched-данные одного стенда M1 (8 логических CPU/16 ГиБ). Это
M1-derived эвристика и для других восьмиядерных систем, а не измерение
всех N=8; таблицы имён процессоров нет. N≠8 — только формулы на
подставных caps (`HardwareCapabilities::new`), не измерения;
количественный перенос на M5/другие CPU запрещён. Исключения N=8
(Fast FP32 W2/T2, Slow FP32 W1/T4, Slow INT8 W2/T4) не
экстраполируются на соседние N; для N≠8 действуют общие формулы.
C=W; P=1; значения до RAM-ограничения.

## 6. Старые и новые профили (N=8, 16 ГиБ, цель)

| Модель/точность | Старый Optimal | Новый Optimal (N=8) | Старый Productive | Новый Productive (N=8) | Причина |
|---|---|---|---|---|---|
| Fast FP32 | P1W2C2T4 | **P1W2C2T2** | P1W4C4T1 | **P1W2C2T2** (=Optimal) | D3: W2/T2 throughput +22.7% к W1/T4; внутри W2 медианы T2/T4 близки, T2 лучше TTFC/CPU; 3P/4P FP32 SKIP (≈4.8/5.9 ГиБ) |
| Fast INT8 | P1W2C2T4 | **P1W2C2T3** | P1W4C4T1 | **P1W4C4T2** | T3: 1P +13.5%, 2P медианы T3/T4 близки при меньшем CPU; Productive: throughput +14% к 2P/T3 в 3/3 блоках |
| Slow FP32 | P1W2C2T4 | **P1W1C1T4** | P1W4C4T1 | **P1W1C1T4** (=Optimal) | 2P/T4 throughput +9.5% <10% при TTFC вдвое хуже и RSS +610 МиБ; Productive=Optimal |
| Slow INT8 | P1W2C2T4 | **P1W2C2T4** | P1W4C4T1 | **P1W2C2T4** (=Optimal) | 2P/T4 +34.7% против 1P; T4 лучше T2 по TTFC/разбросу; Productive=Optimal |
| Custom ONNX | P1W2C2T4 | **P1W1C1T4** | P1W4C4T1 | **P1W1C1T4** (=Optimal) | неизвестная модель/точность — консервативно |

Старые tuple — исторические значения G6.6/G6.8; они не объявляются
измеренными под новую модель. Новые tuple — цель при N=8 и достаточной
RAM; эффективные значения могут быть ниже по RAM (см. §4).

## 7. Тесты и регрессия

- **Pure rules** (`g610_profile_selection_rules`): FP32/INT8/Slow/Custom,
  target/effective, RAM boundary 3 ГиБ, RAM unknown (fallback), «даже 1
  Pocket не помещается» → `available=false`, N=8/10/15/18/32/64, Fast
  INT8 Productive T≤3, старые canonical tuple → legacy-профиль.
- **D1 first-run** (`g610_first_run_profile_and_ram_boundaries`,
  `first_run_applies_current_optimal_profile`,
  `first_run_profile_survives_restart`): FirstRun применяет новый
  Optimal (default Slow W1/T4; Fast FP32 W2/T2), низкая RAM → W1,
  полностью недоступная → `available=false`, выбор переживает restart.
  Сохранённый старый авто-профиль не мигрирует молча
  (`loaded_auto_profile_is_not_silently_migrated`), Custom не трогается.
- **D2 fallback** (`g610_productive_ram_fallback`,
  `g610_model_change_uses_effective_fallback`): fit=1/2/3/4 для Fast
  INT8 N=8 → Optimal W1/2/2-T3, W4/T2; fit=0 unavailable; N=10/15/18/32/64
  при урезании — effective Optimal; смена модели при низкой RAM
  применяет effective settings.
- **Миграция** (`g610_legacy_profile_migration`): JSON без `profile` с
  tuple 1×4/C4/T1 → Productive; неканонический tuple → Custom без
  переписывания P/W/C/T; явный `profile` авторитетен.
- **Смена модели** (`g610_model_change_reapplies_target`): активный
  авто-профиль пересчитывает effective-конфигурацию; Custom и повторная
  смена той же модели не трогаются.
- **GUI/settings**: существующие round-trip/load/save/unknown-keys и
  ручная правка → Custom; новых полей/формата JSON нет.
- `cargo fmt --check` — чисто; `cargo clippy --all-targets` — 0
  предупреждений; `cargo test --workspace` — **370 passed / 0 failed /
  22 ignored** (debug); release — те же 370/0/22; `cargo build
  --release` — успешно.
- Найден и исправлен race в chunkpipe: ошибка воркера прошлого файла
  могла ложно пометить Failed следующий файл. `busy` теперь хранит
  `(pos, index)`, `ChunkFailed` сразу снимает `ready/alive` с
  терминального воркера, а `busy_matches_file` отсекает поздние события
  предыдущего файла. Детерминированный regression —
  `late_worker_event_of_previous_file_is_ignored`; интеграционный —
  `chunkpipe_e2e_worker_error_keeps_process_alive`.
- `platform_memory_measurement_is_sane` больше не сравнивает оценку с
  ДРУГИМ замером памяти (фоновая RAM менялась) — проверяется
  согласованность с тем же снимком. Финальный стресс: 12/12 полных
  release- и 3/3 debug-прогонов зелёные (до фиксов были редкие падения
  на chunkpipe E2E и этом memory-тесте).
- **Production parity D-final** при T=2/seed 42, P1W2C2T2 vs
  P2W1C2T2 (2 Pocket): INT8 — 734 924 байта, SHA `ec371975…` у обоих;
  FP32 — 702 764 байта, SHA `bb2991fa…` у обоих; R1 INT8
  P1W1C1T2/P2W1C1T2 — 428 924 байта, SHA `885a2ecf…` у обоих.
  SHA совпадают с G6.9; P1↔P>1 покрыты на 2 Pocket. Это проверяет
  production dispatcher после race fix; синтез не менялся.
- CLI smoke (короткий текст, 1 чанк): два прогона SHA256
  `49a8ad381da4579ecc68f19ba70287f88d1eb62265c31dcee4ec5a1ecaf07c99`
  — совпадает с G6.9-эталоном; семантика синтеза не менялась.

## 8. Ограничения

- Длинные серии (включая D3): 75 валидных matched-строк и 27 SKIP;
  short+memory добавляют 7 валидных и 4 SKIP — итого 82/31 (113 строк,
  плюс 1 warmup вне матрицы). n=3 у большинства кандидатов, Slow FP32
  P1W2C2T4 — n=2 (третий повтор SKIP). До 5 повторов не расширялось:
  эффекты либо превышали 10% в 3/3 блоках, либо упирались в admission.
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
python3 tools/g610_matched.py --group fast \
  --configs "1,1,1,4;1,2,2,2" --reps 3 \
  --session g610d3 --cohort fast_fp32_w1w2 \
  --tsv out/g610/fast_fp32_w1w2.tsv \
  --failures out/g610/failures.tsv
```

Полные matched-строки — `docs/G610_MATCHED.tsv`; сводки — в таблицах
выше. Артефакты `out/g610/*` в Git не коммитятся.
