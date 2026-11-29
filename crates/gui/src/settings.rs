//! Настройки GUI (G1/G5/G6.5): собственный JSON (`PocketTTS-GUI-Rust.json`),
//! round-trip с сохранением неизвестных ключей, безопасная атомарная запись
//! (unique tmp + атомарная замена — старый файл не разрушается при сбое
//! сериализации). Импорт из Python-GUI удалён в G5: приложение читает только
//! собственный конфиг. G6.5 (переименование приложения): одноразовая
//! миграция настроек из прежнего имени файла `shtorm_gui_settings.json` —
//! старый файл только читается и никогда не удаляется/не изменяется
//! автоматически.
//!
//! Размещение конфига: `.app` bundle — `~/Library/Application
//! Support/PocketTTS-GUI-Rust/` (внутрь bundle ничего не пишется;
//! портативный конфиг рядом с exe читается как кандидат миграции);
//! dev-запуск — рядом с exe, как раньше.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use shtorm_engine::{EosTail, ModelPrecision};
use text_processing::ChunkingMode;

/// Порог EOS в настройках GUI (G4.1/G5). В интерфейсе G5 выбранное значение —
/// всегда число; `Auto` оставлен только как совместимый алиас старых конфигов
/// (`"auto"` читается как `Fixed(-4.0)`, новый JSON пишет число).
/// Порог — встроенное значение −4.0 движка teratts-android: НЕ читает
/// runtime.json модели и не создаёт отдельного автоматического алгоритма.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EosThresholdSetting {
    /// Устаревший алиас «Авто»; в GUI больше не показывается.
    Auto,
    Fixed(f32),
}

impl EosThresholdSetting {
    /// Историческое значение «Авто» — константа порога teratts-android.
    pub const AUTO_VALUE: f32 = -4.0;

    pub fn value(self) -> f32 {
        match self {
            Self::Auto => Self::AUTO_VALUE,
            Self::Fixed(v) => v,
        }
    }
}

/// Варианты порога EOS (числовые; «Авто» в списке G5 отсутствует).
pub const EOS_THRESHOLD_CHOICES: &[f32] = &[
    -6.0, -5.0, -4.0, -3.0, -2.0, -1.5, -1.0, -0.5, 0.0, 0.5, 1.0,
];
/// Варианты хвоста EOS (кадров), кроме None.
pub const EOS_TAIL_CHOICES: &[u32] = &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10];

// ---- serde: «auto»/«none» — строки, числа — числа (None ≠ 0) ------------------

mod eos_threshold_serde {
    use super::EosThresholdSetting;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(t: &EosThresholdSetting, s: S) -> Result<S::Ok, S::Error> {
        match t {
            // G5: даже устаревший алиас пишется числом — в новых конфигах
            // строки "auto" больше не появляются.
            EosThresholdSetting::Auto => s.serialize_f32(EosThresholdSetting::AUTO_VALUE),
            EosThresholdSetting::Fixed(v) => s.serialize_f32(*v),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<EosThresholdSetting, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Str(String),
            F32(f32),
        }
        match Repr::deserialize(d)? {
            // старые конфиги хранят число (в т.ч. −4.0) — это Fixed
            Repr::F32(v) => Ok(EosThresholdSetting::Fixed(v)),
            Repr::Str(s) => match s.trim().to_ascii_lowercase().as_str() {
                // G5: старое "auto" мигрирует в число −4.0 (без варианта Auto)
                "auto" => Ok(EosThresholdSetting::Fixed(EosThresholdSetting::AUTO_VALUE)),
                other => {
                    // потерянные старые строковые метки («-4» и т.п.) — число
                    other
                        .replace(',', ".")
                        .parse::<f32>()
                        .map(EosThresholdSetting::Fixed)
                        .map_err(serde::de::Error::custom)
                }
            },
        }
    }
}

mod eos_tail_serde {
    use super::EosTail;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(t: &EosTail, s: S) -> Result<S::Ok, S::Error> {
        match t {
            EosTail::Default => s.serialize_str("none"),
            EosTail::Fixed(n) => s.serialize_u32(*n),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<EosTail, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Str(String),
            U32(u32),
        }
        match Repr::deserialize(d)? {
            Repr::U32(n) if n <= 10 => Ok(EosTail::Fixed(n)),
            Repr::U32(n) => Err(serde::de::Error::custom(format!(
                "хвост EOS: максимум 10, получено {n}"
            ))),
            Repr::Str(s) if s.trim().eq_ignore_ascii_case("none") => Ok(EosTail::Default),
            Repr::Str(s) => Err(serde::de::Error::custom(format!(
                "хвост EOS: 'none' или число 0..=10, получено '{s}'"
            ))),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GuiSettings {
    // Источник и голос
    /// Путь к текстовому файлу (одиночный режим) или каталогу (batch).
    pub text_file: String,
    /// true — рекурсивная пакетная обработка каталога `text_file`.
    pub batch: bool,
    pub voice_wav: String,
    // Модель и устройство
    pub model: ModelChoice,
    pub model_dir: String,
    /// Базовый каталог ONNX-моделей (fast = {base}/ru-v2-fast, slow = …slow).
    pub onnx_base: String,
    /// Явный путь onnxruntime.dll CPU (пусто — авто-поиск в deps проекта).
    pub ort_cpu_dll: String,
    /// Intra-op потоки ORT (паритет с CLI --threads, дефолт 4).
    pub threads: u32,
    // Параметры генерации
    pub temperature: f32,
    pub decode_steps: u32,
    /// Порог EOS: «Авто» (= −4.0) или число. G4.1.
    #[serde(with = "eos_threshold_serde")]
    pub eos_threshold: EosThresholdSetting,
    /// Хвост EOS для чанков ≤4 слов: None (штатная политика движка 5/3)
    /// или число 0..=10. Значение передаётся движку напрямую, без
    /// пересчёта (Python-значения 6/4 не используются). G4.1.
    #[serde(with = "eos_tail_serde")]
    pub eos_tail_short: EosTail,
    /// Хвост EOS для чанков ≥5 слов. G4.1.
    #[serde(with = "eos_tail_serde")]
    pub eos_tail_long: EosTail,
    pub seed: i64,
    pub brightness_db: f32,
    pub denoise: bool,
    pub anti_repeat: bool,
    // Паузы и воркеры
    pub pause_scale: f32,
    pub paragraph_pause_s: f32,
    pub max_tokens: u32,
    /// G7: алгоритм разбиения текста. Сериализация — нормативный контракт
    /// `"chunking_mode": "standard" | "teratts_android"`; неизвестное
    /// значение — ошибка чтения конфига (без молчаливой подмены режима).
    pub chunking_mode: ChunkingMode,
    /// G7: лимит чанка в Unicode-символах (только TeraTtsAndroid; GUI
    /// 50..=300 шаг 10). Хранится как есть: 0 отвергается планом явной
    /// ошибкой, значения вне диапазона клампятся только в виджете.
    #[serde(default = "default_max_chunk_chars")]
    pub max_chunk_chars: u32,
    /// None = автомат (2), ручной выбор не перезаписывается. G6.6: поле
    /// управляет ТОЛЬКО воркерами чанков одиночного файла; пакетная
    /// обработка — `parallel_cpu`.
    pub workers: Option<u32>,
    /// G6.6: пакетная параллельная обработка.
    pub parallel_cpu: ParallelSettings,
    // Вывод
    pub format: OutputFormatChoice,
    pub mp3_preset: String,
    /// Пресет Opus — отдельный от MP3: при смене формата используется
    /// соответствующий пресет, несовместимый не подставляется молча.
    pub opus_preset: String,
    pub out_dir: String,
    pub chunk_log: bool,
    pub ffmpeg_path: String,
    /// G5: разрешить замену готового аудиофайла назначения. По умолчанию
    /// выключено. Замена выполняется только после успешного синтеза
    /// (sink пишет `.partial`, публикация — MoveFileExW REPLACE).
    pub overwrite_existing: bool,
    /// G5: тёмное оформление окна (по умолчанию да; светлое — по выбору).
    pub theme_dark: bool,
    // UI (фактические состояния свёрток; синхронизируются с egui-памятью)
    pub source_open: bool,
    pub model_open: bool,
    pub gen_open: bool,
    pub pauses_open: bool,
    pub out_open: bool,
    /// Неизвестные ключи (сохраняются при save/load без потерь).
    #[serde(flatten, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, serde_json::Value>,
    /// R14: неизвестные ключи ВНУТРИ `parallel_cpu` — сохраняются при
    /// load/save так же, как top-level `extra` (в сам файл подмешиваются
    /// при сохранении; в JSON как отдельное поле не попадают).
    #[serde(skip)]
    pub parallel_extra: BTreeMap<String, serde_json::Value>,
}

/// Выбор модели в GUI (G6.3: один список — вариант сразу определяет и
/// Fast/Slow, и точность графов; отдельного поля «точность» нет).
///
/// Сериализация: старые значения `"Fast"`/`"Slow"`/`"Custom"` сохраняют
/// прежнюю семантику (FP32); INT8-варианты — однозначные `"FastInt8"`/
/// `"SlowInt8"`. FP32 — значение по умолчанию.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelChoice {
    Fast,
    Slow,
    /// Fast + смешанные INT8-графы (main/flow/decoder квантованные,
    /// encoder/text_conditioner — FP32; G6.3).
    FastInt8,
    /// Slow + смешанные INT8-графы (G6.3).
    SlowInt8,
    Custom,
}

impl ModelChoice {
    /// Точность графов для этого варианта (движковое представление).
    pub fn precision(&self) -> ModelPrecision {
        match self {
            ModelChoice::FastInt8 | ModelChoice::SlowInt8 => ModelPrecision::Int8,
            _ => ModelPrecision::Fp32,
        }
    }
    /// Каталог внутри onnx_base (Custom разрешается отдельно по model_dir).
    pub fn sub_dir(&self) -> Option<&'static str> {
        match self {
            ModelChoice::Fast | ModelChoice::FastInt8 => Some("ru-v2-fast"),
            ModelChoice::Slow | ModelChoice::SlowInt8 => Some("ru-v2-slow"),
            ModelChoice::Custom => None,
        }
    }
    pub fn label(&self) -> &'static str {
        match self {
            ModelChoice::Fast => "Shtorm-v2 Fast (FP32)",
            ModelChoice::FastInt8 => "Shtorm-v2 Fast (INT8)",
            ModelChoice::Slow => "Shtorm-v2 Slow (FP32)",
            ModelChoice::SlowInt8 => "Shtorm-v2 Slow (INT8)",
            ModelChoice::Custom => "Свой каталог ONNX",
        }
    }
}

// ============ G6.6: единая модель параллельной обработки ============

/// G6.6/G6.10: профиль — НАМЕРЕНИЕ пользователя (`Optimal`/`Productive`),
/// а не вывод из пары P/W. Пресет задаёт полную конфигурацию на момент
/// выбора; ручная правка любого поля переводит профиль в `Custom` и
/// сохраняется как есть.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ParallelProfile {
    #[default]
    Optimal,
    Productive,
    /// Ручная конфигурация (состояние, а не кнопка).
    Custom,
}

impl ParallelProfile {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Optimal => "Оптимальный",
            Self::Productive => "Производительный",
            Self::Custom => "Свой",
        }
    }
}

/// PRODUCTIVE MAX THROUGHPUT (PR №5): измеренная на M1 (8 логических ядер,
/// 16 ГиБ) точка профиля «Производительный» для N=8 — (W, T); C=W, P=1.
/// Метод: production `execute_batch`, long-корпус 124 чанка, matched-блоки
/// (3 валидных повтора), медиана throughput `audio_s/wall_s`. Прежнее
/// правило «прирост ≥10% иначе Productive=Optimal» отменено: профиль
/// выбирает максимум измеренной медианной throughput, даже если выигрыш
/// небольшой, а RSS/TTFC выше. Доказательства и разброс —
/// `docs/PRODUCTIVE_MAX_THROUGHPUT.md`.
pub(crate) const FAST_FP32_N8_PRODUCTIVE: (u32, u32) = (4, 2);
pub(crate) const FAST_INT8_N8_PRODUCTIVE: (u32, u32) = (4, 4);
pub(crate) const SLOW_FP32_N8_PRODUCTIVE: (u32, u32) = (4, 2);
pub(crate) const SLOW_INT8_N8_PRODUCTIVE: (u32, u32) = (4, 2);

/// Короткие объяснения цели для диагностики профиля в GUI (без
/// benchmark-таблиц; числа — в docs/PRODUCTIVE_MAX_THROUGHPUT.md).
pub(crate) const FAST_FP32_N8_PRODUCTIVE_NOTE: &str =
    "N=8: максимум измеренной медианной throughput — 4 Pocket/T2";
pub(crate) const FAST_INT8_N8_PRODUCTIVE_NOTE: &str =
    "N=8: максимум измеренной медианной throughput — 4 Pocket/T4";
pub(crate) const SLOW_FP32_N8_PRODUCTIVE_NOTE: &str =
    "N=8: максимум измеренной медианной throughput — 4 Pocket/T2";
pub(crate) const SLOW_INT8_N8_PRODUCTIVE_NOTE: &str =
    "N=8: максимум измеренной медианной throughput — 4 Pocket/T2";

/// G6.6/G6.7: единая модель параллельной обработки.
///
/// Определения (ТЗ G6.7):
/// - `processes` — число ДОЧЕРНИХ рабочих процессов с Pocket (не считая
///   GUI-диспетчер); при P=1 пул живёт в основном процессе приложения;
/// - `workers_per_process` — постоянных Pocket (ONNX-сессий) в каждом
///   рабочем процессе; Pocket переживает файлы задания;
/// - `max_concurrent_chunks` — верхний предел ОДНОВРЕМЕННО синтезируемых
///   чанков ТЕКУЩЕГО файла (файлов в обработке всегда максимум 1);
/// - `ort_threads` — intra-op потоки ONNX Runtime на ОДНУ ONNX-сессию.
///
/// `total_pockets = processes × workers_per_process`;
/// `active_chunks = min(max_concurrent_chunks, total_pockets, remaining_chunks)`.
/// Процесс, Pocket и ORT-поток — разные понятия и не взаимозаменяемы; C не
/// создаёт дополнительные Pocket.Исторический ключ G6.6
/// `max_concurrent_files` читается как стартовое значение C (семантика
/// параметра изменилась: предел файлов → предел чанков; см. docs/G6_7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ParallelSettings {
    pub profile: ParallelProfile,
    pub processes: u32,
    pub workers_per_process: u32,
    pub max_concurrent_chunks: u32,
    pub ort_threads: u32,
}

impl Default for ParallelSettings {
    /// Историческая serde/legacy-пара 1×2/C2/T4 (НЕ текущий Optimal на
    /// 8 CPU). Production first-run без конфига применяет
    /// `select_preset(Optimal, model, caps)` один раз; сохранённые JSON
    /// не мигрируются молча и ждут явного нажатия профиля.
    fn default() -> Self {
        Self {
            profile: ParallelProfile::Optimal,
            processes: 1,
            workers_per_process: 2,
            max_concurrent_chunks: 2,
            ort_threads: 4,
        }
    }
}

/// G6.8: лимиты параллельной обработки определяются реальными
/// характеристиками компьютера (см. `hwlimits`): жёсткие диапазоны
/// `1 ≤ P ≤ N`, `1 ≤ W ≤ floor(N/P)`, `1 ≤ C ≤ P×W`, `1 ≤ T ≤ 16`,
/// где N — логические ядра CPU (`available_parallelism`, без таблиц
/// процессоров — новые поколения Apple Silicon поддерживаются
/// автоматически). Фиксированные потолки (P≤2, W≤2, P×W≤4) сняты; оценка
/// RAM (`hwlimits::assess_ram`) — только предупреждение в GUI и журнале
/// запуска, не условие запуска (RAM ADVISORY HOTFIX).
impl ParallelSettings {
    pub fn total_pockets(&self) -> u32 {
        self.processes.saturating_mul(self.workers_per_process)
    }

    /// Зажим в жёсткие аппаратные диапазоны ТЕКУЩЕЙ машины (G6.8:
    /// P ≤ N, W ≤ floor(N/P), C ≤ P×W, T 1..=16; насыщающая арифметика —
    /// повреждённые конфиги не переполняются). Возвращает true, если
    /// значения изменились (диагностика переноса настроек с более
    /// мощного компьютера).
    pub fn clamp(&mut self) -> bool {
        self.clamp_to(&crate::hwlimits::HardwareCapabilities::detect())
    }

    /// Зажим в диапазоны заданных характеристик (чистая функция:
    /// тесты на подставных CPU/RAM и вызовы с уже снятыми caps).
    pub fn clamp_to(&mut self, caps: &crate::hwlimits::HardwareCapabilities) -> bool {
        crate::hwlimits::clamp_to_hardware(self, caps)
    }

    /// G6.7.1: планируемое к ЗАГРУЗКЕ число Pocket — единая семантика для
    /// GUI и production. P=1: однопроцессный чанк-пул создаёт min(W, C)
    /// Pocket (лишние сверх C не создаются); P>1: мультипроцессная топология
    /// создаёт все P×W Pocket независимо от C.
    pub fn planned_pockets(&self) -> u32 {
        if self.processes <= 1 {
            self.workers_per_process
                .min(self.max_concurrent_chunks)
                .max(1)
        } else {
            self.total_pockets()
        }
    }

    /// Компактная информационная строка конфигурации. G6.7.1: различает
    /// настроенное и планируемое к загрузке число Pocket (однопроцессный
    /// пул при C < W грузит меньше настроенного); оценка не называется
    /// «фактической» — реальное состояние сообщает журнал выполнения.
    pub fn summary_line(&self) -> String {
        let p = if self.processes == 1 {
            "процесс"
        } else {
            "процесса"
        };
        let planned = self.planned_pockets();
        if self.processes == 1 && planned < self.total_pockets() {
            return format!(
                "{} {} · настроено {} Pocket · будет загружен {} Pocket · до {} чанков · ORT {}",
                self.processes,
                p,
                self.total_pockets(),
                planned,
                self.max_concurrent_chunks,
                self.ort_threads
            );
        }
        format!(
            "{} {} · {} Pocket · до {} чанков · ORT {}",
            self.processes,
            p,
            self.total_pockets(),
            self.max_concurrent_chunks,
            self.ort_threads
        )
    }

    /// G6.10 / RAM ADVISORY HOTFIX (PR №3) / PRODUCTIVE MAX THROUGHPUT
    /// (PR №5): единая ЧИСТАЯ функция выбора автоматического профиля.
    ///
    /// Цель определяется ТОЛЬКО процессором (N), моделью и точностью — от
    /// мгновенной оценки доступной RAM она НЕ зависит: при каждом явном
    /// клике, на first-run и при смене модели (не Custom) применяются целевые
    /// CPU-valid значения. Предупреждение о RAM — отдельный механизм
    /// (`hwlimits::assess_ram`), он никогда не урезает профиль и не
    /// пересчитывается между кадрами/во время задания.
    ///
    /// «Оптимальный» — баланс скорости, RAM и времени первого результата;
    /// формулы G6.10 сохранены без изменений.
    ///
    /// «Производительный» (PR №5) — максимум ИЗМЕРЕННОЙ медианной
    /// throughput длительного синтеза (`audio_s/wall_s`, startup включён).
    /// Порог «≥10% иначе Optimal» отменён: небольшой устойчивый выигрыш
    /// достаточен; рост RSS/TTFC сам по себе не отклоняет более быстрый
    /// валидный вариант; SKIP/ABORT/FAIL и единичный рекорд не побеждают.
    /// При близких медианах выбирается более простой уже проверенный
    /// вариант, разброс сообщается в docs/PRODUCTIVE_MAX_THROUGHPUT.md.
    ///
    /// Измеренная точка N=8 (M1, 8 лог. ядер, long 124 чанка, 3
    /// matched-блока): Fast FP32 — W4/T2 (W3/T3 и W4/T4 в пределах шума),
    /// Fast INT8 — W4/T4, Slow FP32 — W4/T2, Slow INT8 — W4/T2. Для N≠8 W и
    /// T масштабируются пропорционально N от этой точки
    /// (`W = clamp(round(W8·N/8), 1, 4)`,
    /// `T = clamp(max(round(T8·N/8), ceil(N/W)), 1, 4)`) — это явная
    /// экстраполяция, а не измерение другого CPU; N=8 воспроизводится
    /// точно. Неизвестная ONNX-модель (`Custom`) не получает Fast/Slow-
    /// эвристику: Productive=Optimal (консервативно).
    ///
    /// P=1: matched-серии P2W2/P2W1/P4W1 не были быстрее in-process
    /// чанк-пула; ручной P>1 не ограничен. C=W. Единственное ограничение
    /// цели — жёсткий CPU-предел W ≤ floor(N/P)
    /// (`max_workers_per_process(1)`); RAM не влияет.
    pub fn select_preset(
        profile: ParallelProfile,
        model: ModelChoice,
        caps: &crate::hwlimits::HardwareCapabilities,
    ) -> Option<PresetSelection> {
        if profile == ParallelProfile::Custom {
            return None;
        }
        let n = caps.logical_cpus.max(1);
        let fast = matches!(model, ModelChoice::Fast | ModelChoice::FastInt8);
        let w_opt = (n / 4).clamp(1, 4);
        let fast_int8 = matches!(model, ModelChoice::FastInt8);
        let fast_fp32 = matches!(model, ModelChoice::Fast);
        let slow_int8 = matches!(model, ModelChoice::SlowInt8);
        // G6.10 matched N=8 (Optimal не менялся):
        // - Fast FP32: T2 при 2P равен T4 по throughput (0.3679/0.3676),
        //   но TTFC 5.94/8.07 c и CPU ниже; 1P T2 уступает T4 4.6% (<10%).
        //   Для N!=8 — T=clamp(N,1,4).
        // - Fast INT8: T3 (1P +13.5%, 2P ≈T4 при меньшем CPU).
        // - Slow/Custom: T4.
        let t_opt = if fast_int8 {
            n.clamp(1, 3)
        } else if fast_fp32 {
            if n == 8 {
                2
            } else {
                n.clamp(1, 4)
            }
        } else {
            n.clamp(1, 4)
        };
        let mut reasons = Vec::new();
        // Slow FP32/Custom на N=8: 1 Pocket/T4 (2P/T4 throughput +9.5% <10% при худших
        // TTFC/RAM). Slow INT8: 2 Pocket/T4 (matched +35% к 1P/T4).
        let slow_w = if n == 8 && !slow_int8 {
            1
        } else {
            w_opt.min(2)
        };
        let (target_w, target_t) = match profile {
            ParallelProfile::Optimal if fast => (w_opt, t_opt),
            ParallelProfile::Optimal => (slow_w, t_opt),
            ParallelProfile::Productive => {
                let measured = match model {
                    ModelChoice::Fast => {
                        Some((FAST_FP32_N8_PRODUCTIVE, FAST_FP32_N8_PRODUCTIVE_NOTE))
                    }
                    ModelChoice::FastInt8 => {
                        Some((FAST_INT8_N8_PRODUCTIVE, FAST_INT8_N8_PRODUCTIVE_NOTE))
                    }
                    ModelChoice::Slow => {
                        Some((SLOW_FP32_N8_PRODUCTIVE, SLOW_FP32_N8_PRODUCTIVE_NOTE))
                    }
                    ModelChoice::SlowInt8 => {
                        Some((SLOW_INT8_N8_PRODUCTIVE, SLOW_INT8_N8_PRODUCTIVE_NOTE))
                    }
                    // Неизвестная модель: Fast/Slow-числа не переносятся.
                    ModelChoice::Custom => None,
                };
                match measured {
                    Some(((w8, t8), note)) => {
                        // Пропорциональная экстраполяция от измеренной
                        // точки N=8; потолки 4/4, T не ниже заполнения ядер.
                        let w = ((w8 as f64 * n as f64 / 8.0).round() as u32).clamp(1, 4);
                        let t_floor = n.div_ceil(w).clamp(1, 4);
                        let t = ((t8 as f64 * n as f64 / 8.0).round() as u32)
                            .max(t_floor)
                            .clamp(1, 4);
                        if n == 8 {
                            reasons.push(note.to_string());
                        } else {
                            reasons.push(format!(
                                "N={n}: экстраполяция от измеренной точки N=8 \
                                 (W{w}/T{t}); не измерение другого CPU"
                            ));
                        }
                        (w, t)
                    }
                    None => {
                        reasons.push(
                            "неизвестная модель: Productive=Optimal (консервативно)".to_string(),
                        );
                        (slow_w, t_opt)
                    }
                }
            }
            ParallelProfile::Custom => unreachable!("Custom обработан выше"),
        };

        // Жёсткий CPU-предел — единственное ограничение цели (RAM не влияет).
        let cpu_w = target_w.min(caps.max_workers_per_process(1)).max(1);
        let (settings_w, settings_t) = if cpu_w >= target_w {
            (target_w, target_t)
        } else {
            reasons.push(format!("CPU: W ≤ {cpu_w} при N={n}, P=1"));
            if profile == ParallelProfile::Productive {
                // Цель Productive не помещается в W-предел — применяется
                // проверенный Optimal; намерение сохраняется в profile/target.
                let opt = Self::select_preset(ParallelProfile::Optimal, model, caps)
                    .expect("Optimal-профиль всегда существует");
                reasons.push(format!(
                    "Productive W{target_w}/T{target_t} превышает CPU-предел; применён \
                     Optimal W{}/T{}",
                    opt.settings.workers_per_process, opt.settings.ort_threads
                ));
                (opt.settings.workers_per_process, opt.settings.ort_threads)
            } else {
                (cpu_w, target_t)
            }
        };
        let target = Self {
            profile,
            processes: 1,
            workers_per_process: target_w,
            max_concurrent_chunks: target_w,
            ort_threads: target_t,
        };
        let settings = Self {
            profile,
            processes: 1,
            workers_per_process: settings_w,
            max_concurrent_chunks: settings_w,
            ort_threads: settings_t,
        };
        Some(PresetSelection {
            settings,
            target,
            reasons,
        })
    }

    /// Профиль по совпадению с КАНОНИЧЕСКИМИ таблицами СТАРЫХ пресетов
    /// (G6.6). Используется ТОЛЬКО при миграции конфига, в котором ключ
    /// `profile` отсутствует; никогда не угадывает намерение по текущей
    /// паре P/W. Ручная правка в GUI сразу выставляет `Custom`.
    pub fn legacy_profile_for_tuple(&self) -> ParallelProfile {
        let canonical = |p: u32, w: u32, t: u32| {
            self.processes == p
                && self.workers_per_process == w
                && self.max_concurrent_chunks == p * w
                && self.ort_threads == t
        };
        if canonical(1, 2, 4) {
            ParallelProfile::Optimal
        } else if canonical(1, 4, 1) {
            ParallelProfile::Productive
        } else {
            ParallelProfile::Custom
        }
    }
}

/// G6.10/PR №5: результат выбора автоматического профиля. `target` — цель
/// по процессору/модели/точности, `settings` — конфигурация к применению
/// (равна цели, кроме случая, когда цель Productive превышает жёсткий
/// CPU-предел W). Оценка RAM на выбор не влияет (RAM ADVISORY HOTFIX):
/// профиль всегда доступен, предупреждение о памяти — отдельный механизм.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresetSelection {
    pub settings: ParallelSettings,
    pub target: ParallelSettings,
    pub reasons: Vec<String>,
}

impl PresetSelection {
    /// Компактная диагностика цели и причин отличия применяемой конфигурации.
    pub fn diagnostics_line(&self) -> String {
        let t = &self.target;
        let e = &self.settings;
        let tuple = |s: &ParallelSettings| {
            format!(
                "P{} W{} C{} T{}",
                s.processes, s.workers_per_process, s.max_concurrent_chunks, s.ort_threads
            )
        };
        let base = if t == e {
            format!("цель: {}", tuple(t))
        } else {
            format!("цель: {} · применено (CPU-предел): {}", tuple(t), tuple(e))
        };
        if self.reasons.is_empty() {
            base
        } else {
            format!("{base} · {}", self.reasons.join("; "))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutputFormatChoice {
    Wav,
    Mp3,
    Opus,
}

impl OutputFormatChoice {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Wav => "WAV",
            Self::Mp3 => "MP3",
            Self::Opus => "Opus",
        }
    }
    /// Расширение итогового файла (как sink::OutputFormat::extension).
    pub fn extension_str(&self) -> &'static str {
        match self {
            Self::Wav => "wav",
            Self::Mp3 => "mp3",
            Self::Opus => "opus",
        }
    }
    /// Нужен ли ffmpeg (MP3/Opus) — WAV пишется напрямую.
    pub fn needs_ffmpeg(&self) -> bool {
        !matches!(self, Self::Wav)
    }
}

/// Допустимые пресеты качества по форматам (метки как в Python GUI).
pub const MP3_PRESETS: &[&str] = &[
    "-V0 (Максимальное)",
    "-V2 (Высокое)",
    "-V4 (Среднее)",
    "192k",
    "128k",
];
pub const OPUS_PRESETS: &[&str] = &["opus 96k", "opus 64k", "opus 32k"];

fn default_max_chunk_chars() -> u32 {
    150
}

impl Default for GuiSettings {
    fn default() -> Self {
        Self {
            text_file: String::new(),
            batch: false,
            voice_wav: String::new(),
            model: ModelChoice::Slow,
            model_dir: String::new(),
            // G4: пусто = автопоиск <exe>/models (портативно) или dev-fallback;
            // абсолютные пути профиля разработчика в дефолт не зашиваются.
            onnx_base: String::new(),
            ort_cpu_dll: String::new(),
            threads: 4,
            temperature: 0.3,
            decode_steps: 1,
            // G5: порог по умолчанию — явное число −4.0 (значение
            // teratts-android); «Авто» в интерфейсе больше нет.
            // Хвосты — явные Fixed(5)/Fixed(3). Python-пересчёт 6/4 не
            // переносится.
            eos_threshold: EosThresholdSetting::Fixed(-4.0),
            eos_tail_short: EosTail::Fixed(5),
            eos_tail_long: EosTail::Fixed(3),
            seed: 42,
            brightness_db: 8.0,
            denoise: false,
            anti_repeat: true,
            pause_scale: 1.0,
            paragraph_pause_s: 0.9,
            max_tokens: 50,
            chunking_mode: ChunkingMode::Standard,
            max_chunk_chars: 150,
            workers: None,
            parallel_cpu: ParallelSettings::default(),
            format: OutputFormatChoice::Wav,
            mp3_preset: "-V2 (Высокое)".into(),
            opus_preset: "opus 64k".into(),
            out_dir: "output".into(),
            chunk_log: false,
            ffmpeg_path: String::new(),
            // защита существующих аудиокниг по умолчанию: без явного согласия
            // пользователя готовые файлы не заменяются
            overwrite_existing: false,
            theme_dark: true,
            source_open: true,
            model_open: true,
            gen_open: true,
            pauses_open: true,
            out_open: true,
            extra: BTreeMap::new(),
            parallel_extra: BTreeMap::new(),
        }
    }
}

impl GuiSettings {
    /// Пресет, соответствующий текущему формату (WAV — пусто). При смене
    /// формата берётся собственный пресет формата — без неявных фолбэков.
    pub fn preset_for_format(&self) -> &str {
        match self.format {
            OutputFormatChoice::Wav => "",
            OutputFormatChoice::Mp3 => &self.mp3_preset,
            OutputFormatChoice::Opus => &self.opus_preset,
        }
    }

    /// Рекомендованное число воркеров (A4: 2).
    pub fn effective_workers(&self) -> u32 {
        self.workers.unwrap_or(2)
    }

    /// Зажим значений в допустимые диапазоны (как Python GUI). Возвращает
    /// true, если параллельная конфигурация была скорректирована под
    /// аппаратные лимиты этого устройства (G6.8: диагностика переноса
    /// настроек с более мощного компьютера; оценка доступной RAM значения
    /// НЕ уменьшает — память только предупреждается).
    pub fn clamped(&mut self) -> bool {
        self.temperature = self.temperature.clamp(0.05, 1.5);
        self.decode_steps = self.decode_steps.clamp(1, 8);
        // порог: зажимается числовая часть; устаревший Auto не трогаем
        // (в GUI он не создаётся, load "auto" сразу даёт Fixed(-4.0))
        if let EosThresholdSetting::Fixed(v) = self.eos_threshold {
            self.eos_threshold = EosThresholdSetting::Fixed(v.clamp(-20.0, 20.0));
        }
        // хвосты: Fixed зажимается в 0..=10, None (Default) не меняется
        for tail in [&mut self.eos_tail_short, &mut self.eos_tail_long] {
            if let EosTail::Fixed(n) = *tail {
                *tail = EosTail::Fixed(n.min(10));
            }
        }
        self.brightness_db = self.brightness_db.clamp(0.0, 12.0);
        self.pause_scale = self.pause_scale.clamp(0.0, 2.0);
        self.paragraph_pause_s = self.paragraph_pause_s.clamp(0.0, 3.0);
        self.max_tokens = self.max_tokens.clamp(10, 300);
        self.threads = self.threads.clamp(1, 16);
        if let Some(w) = self.workers {
            self.workers = Some(w.clamp(1, 12));
        }
        // G6.8: аппаратные диапазоны параллельной обработки (P ≤ N,
        // W ≤ floor(N/P), C ≤ P×W — см. hwlimits)
        self.parallel_cpu.clamp()
    }

    /// G6.6: конфигурация пакетной параллельной обработки текущего
    /// устройства (клампы применены в `clamped()`).
    pub fn parallel_config(&self) -> ParallelSettings {
        self.parallel_cpu
    }

    /// G6.6: записать конфигурацию параллельной обработки.
    pub fn set_parallel_config(&mut self, cfg: ParallelSettings) {
        self.parallel_cpu = cfg;
    }

    /// G6.10/D2: смена модели/точности при активном авто-профиле применяет
    /// ЦЕЛЕВУЮ конфигурацию профиля для новой модели/точности (как нажатие
    /// кнопки профиля; от оценки RAM не зависит — RAM ADVISORY HOTFIX).
    /// `Custom` и неизменная модель не трогаются; между кадрами/во время job
    /// ничего автоматически не пересчитывается. Возвращает true, если
    /// конфигурация изменена.
    pub fn apply_model_change_profile(
        &mut self,
        old_model: ModelChoice,
        caps: &crate::hwlimits::HardwareCapabilities,
    ) -> bool {
        if self.model == old_model || self.parallel_cpu.profile == ParallelProfile::Custom {
            return false;
        }
        let Some(sel) =
            ParallelSettings::select_preset(self.parallel_cpu.profile, self.model, caps)
        else {
            return false;
        };
        if sel.settings == self.parallel_cpu {
            return false;
        }
        self.parallel_cpu = sel.settings;
        true
    }

    /// G6.10/D1: первый запуск без конфига — один раз применить новый
    /// Optimal для текущей модели/точности и caps. Возвращает выбор с
    /// target/effective/reasons для диагностики; P/W/C/T сохраняются в
    /// настройках и попадут в автосейв при штатном закрытии. Уже
    /// сохранённые JSON эта функция не вызывает.
    pub fn initialize_first_run_profile(
        &mut self,
        caps: &crate::hwlimits::HardwareCapabilities,
    ) -> Option<PresetSelection> {
        let sel = ParallelSettings::select_preset(ParallelProfile::Optimal, self.model, caps)?;
        self.parallel_cpu = sel.settings;
        Some(sel)
    }
}

/// Имя собственного конфига (G6.5: переименование приложения — новое имя).
pub const SETTINGS_FILE: &str = "PocketTTS-GUI-Rust.json";
/// Прежнее имя конфига до переименования приложения (G6.5). Используется
/// ТОЛЬКО для чтения при миграции; автоматически не удаляется и не меняется.
pub const LEGACY_SETTINGS_FILE: &str = "shtorm_gui_settings.json";

/// Путь собственного конфига.
///
/// Два режима (см. platform.rs):
/// - `.app` bundle — `~/Library/Application Support/PocketTTS-GUI-Rust/`
///   (внутрь bundle ничего не пишется; каталог создаётся при первом
///   обращении);
/// - разработческий запуск из target/release — рядом с exe, как раньше
///   (портативный стиль; поведение dev-машины не меняется).
pub fn settings_path() -> PathBuf {
    if crate::platform::is_app_bundle() {
        if let Some(dir) = crate::platform::app_support_dir() {
            return dir.join(SETTINGS_FILE);
        }
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(SETTINGS_FILE)))
        .unwrap_or_else(|| PathBuf::from(SETTINGS_FILE))
}

/// Путь прежнего конфига (до переименования приложения, G6.5): тот же
/// каталог, что и новый конфиг. Читается один раз при старте, если нового
/// файла ещё нет.
pub fn legacy_settings_path() -> PathBuf {
    if crate::platform::is_app_bundle() {
        if let Some(dir) = crate::platform::app_support_dir() {
            return dir.join(LEGACY_SETTINGS_FILE);
        }
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(LEGACY_SETTINGS_FILE)))
        .unwrap_or_else(|| PathBuf::from(LEGACY_SETTINGS_FILE))
}

/// Портативный конфиг рядом с exe (bundle-режим: `Contents/MacOS/…`).
/// Читается ТОЛЬКО как дополнительный кандидат миграции (прошлая схема
/// хранения «настройки рядом с бинарником»); никогда не пишется и не
/// удаляется автоматически.
pub fn exe_portable_settings_path() -> PathBuf {
    crate::resources::exe_dir().join(SETTINGS_FILE)
}

/// Каталог результатов по умолчанию для bundle-режима:
/// `~/Documents/PocketTTS-GUI-Rust/Output` (реальный Documents через
/// системный API — перенаправление папок учтено). В dev-режиме возвращает
/// None (остается прежний относительный `output`).
pub fn default_output_dir() -> Option<PathBuf> {
    crate::platform::default_output_dir()
}

/// Runtime-дефолты bundle-режима (применяются ПОСЛЕ загрузки конфига,
/// до первого использования; сохраняются при первом автосейве):
/// - выходной каталог: пусто или прежний относительный дефолт `output`
///   (в bundle он разрешался бы ВНУТРЬ .app — запрещено) → Documents;
///   ЯВНО выбранный пользователем абсолютный путь не трогается.
fn apply_bundle_runtime_defaults_with(
    bundle: bool,
    doc_out: Option<&Path>,
    s: &mut GuiSettings,
) -> bool {
    if !bundle {
        return false;
    }
    let d = s.out_dir.trim();
    if d.is_empty() || d == "output" {
        if let Some(doc) = doc_out {
            s.out_dir = doc.display().to_string();
            return true;
        }
    }
    false
}

/// Применить runtime-дефолты .app bundle к загруженным настройкам.
/// Возвращает true, если настройки изменились (миграция дефолта).
pub fn apply_bundle_runtime_defaults(s: &mut GuiSettings) -> bool {
    apply_bundle_runtime_defaults_with(
        crate::platform::is_app_bundle(),
        default_output_dir().as_deref(),
        s,
    )
}

pub fn load_settings(path: &Path) -> Result<GuiSettings> {
    let raw =
        std::fs::read_to_string(path).with_context(|| format!("прочитать {}", path.display()))?;
    let mut v: serde_json::Value =
        serde_json::from_str(&raw).with_context(|| format!("разобрать {}", path.display()))?;
    migrate_legacy_parallel_keys(&mut v);
    // R7/G6.10: старый конфиг без ключа `profile` — миграция по СТАРЫМ
    // каноническим таблицам (Optimal 1×2/C2/T4, Productive 1×4/C4/T1);
    // всё остальное — `Custom`, т.е. ручные значения не переписываются.
    // Если ключ profile есть, он авторитетен (намерение пользователя).
    infer_legacy_parallel_profile(&mut v);
    // R14: неизвестные ключи внутри parallel_cpu — round-trip наравне с
    // top-level extra (раньше терялись при сохранении).
    let parallel_extra = unknown_parallel_keys(&v);
    let mut s: GuiSettings =
        serde_json::from_value(v).with_context(|| format!("разобрать {}", path.display()))?;
    s.parallel_extra = parallel_extra;
    Ok(s)
}

/// Известные поля `parallel_cpu` (всё остальное — неизвестные ключи).
const PARALLEL_SETTINGS_KEYS: [&str; 5] = [
    "profile",
    "processes",
    "workers_per_process",
    "max_concurrent_chunks",
    "ort_threads",
];

/// R14: собрать неизвестные ключи объекта `parallel_cpu` (round-trip).
fn unknown_parallel_keys(v: &serde_json::Value) -> BTreeMap<String, serde_json::Value> {
    let Some(obj) = v.get("parallel_cpu").and_then(|p| p.as_object()) else {
        return BTreeMap::new();
    };
    obj.iter()
        .filter(|(k, _)| !PARALLEL_SETTINGS_KEYS.contains(&k.as_str()))
        .map(|(k, val)| (k.clone(), val.clone()))
        .collect()
}

/// G6.10/R7: миграция конфигов, где `parallel_cpu.profile` ещё не
/// сохранялся. Профиль выводится ТОЛЬКО по старым каноническим tuple
/// (Optimal 1×2/C2/T4, Productive 1×4/C4/T1); иначе — `Custom`, и
/// пользовательские P/W/C/T остаются как есть. Наличие ключа `profile`
/// (в т.ч. `Custom`) отменяет вывод.
fn infer_legacy_parallel_profile(v: &mut serde_json::Value) {
    let Some(obj) = v.get_mut("parallel_cpu").and_then(|p| p.as_object_mut()) else {
        return;
    };
    if obj.contains_key("profile") {
        return;
    }
    let num = |k: &str, default: u32| {
        obj.get(k)
            .and_then(|x| x.as_u64())
            .map(|x| x as u32)
            .unwrap_or(default)
    };
    let probe = ParallelSettings {
        profile: ParallelProfile::Optimal,
        processes: num("processes", 1),
        workers_per_process: num("workers_per_process", 2),
        max_concurrent_chunks: num("max_concurrent_chunks", 2),
        ort_threads: num("ort_threads", 4),
    };
    let profile = probe.legacy_profile_for_tuple();
    obj.insert(
        "profile".into(),
        serde_json::to_value(profile).expect("ParallelProfile сериализуется"),
    );
}

/// G6.7: перенос устаревшего ключа `max_concurrent_files` (G6.6, семантика
/// предела файлов) в `max_concurrent_chunks` ДО разбора структуры: при
/// наличии ОБОИХ ключей приоритетен новый (дубль не ломает загрузку), при
/// наличии только старого его числовое значение становится стартовым C.
fn migrate_legacy_parallel_keys(v: &mut serde_json::Value) {
    let Some(obj) = v.as_object_mut() else {
        return;
    };
    for key in ["parallel_cpu"] {
        if let Some(serde_json::Value::Object(sub)) = obj.get_mut(key) {
            if !sub.contains_key("max_concurrent_chunks") {
                if let Some(old) = sub.remove("max_concurrent_files") {
                    sub.insert("max_concurrent_chunks".into(), old);
                }
            }
        }
    }
}

/// Эксклюзивная запись НОВОГО файла (`create_new`): занятое имя — отказ,
/// существующее содержимое никогда не затирается (как write_wav16 в
/// audio-processing; политика SAFETY_AUDIT).
pub fn write_exclusive(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("создать {} (create_new)", path.display()))?;
    f.write_all(bytes)
        .with_context(|| format!("записать {}", path.display()))?;
    Ok(())
}

/// Безопасная запись: сериализация в уникальный tmp (создание ТОЛЬКО
/// эксклюзивно, `create_new` — без TOCTOU-гонки check+write), затем атомарная
/// замена (MoveFileExW REPLACE|WRITE_THROUGH на Windows). При сбое
/// сериализации/записи прежний валидный файл остаётся нетронутым.
/// Замена разрешена ТОЛЬКО для собственного конфига GUI — см. AGENTS.md.
pub fn save_settings(settings: &GuiSettings, path: &Path) -> Result<()> {
    let mut value = serde_json::to_value(settings).context("сериализация настроек")?;
    // R14: вернуть неизвестные ключи внутрь parallel_cpu (поле
    // `parallel_extra` помечено #[serde(skip)] и в JSON само не попадает).
    if !settings.parallel_extra.is_empty() {
        if let Some(par) = value
            .get_mut("parallel_cpu")
            .and_then(|p| p.as_object_mut())
        {
            for (k, val) in &settings.parallel_extra {
                par.insert(k.clone(), val.clone());
            }
        }
    }
    let json = serde_json::to_string_pretty(&value).context("сериализация настроек")?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = path.with_extension(format!("tmp.{nanos}.{}", std::process::id()));
    write_exclusive(&tmp, json.as_bytes())?;
    let res = atomic_replace(&tmp, path);
    if res.is_err() {
        // прежний конфиг цел; tmp остаётся для диагностики (не удаляем)
        eprintln!(
            "примечание: замена конфига не выполнена, черновик: {}",
            tmp.display()
        );
    }
    res
}

#[cfg(windows)]
fn atomic_replace(from: &Path, to: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };
    let wide = |p: &Path| -> Vec<u16> {
        p.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    };
    let (w_from, w_to) = (wide(from), wide(to));
    let ok = unsafe {
        MoveFileExW(
            w_from.as_ptr(),
            w_to.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        let e = std::io::Error::last_os_error();
        anyhow::bail!("MoveFileExW({} -> {}): {e}", from.display(), to.display());
    }
    Ok(())
}

#[cfg(not(windows))]
fn atomic_replace(from: &Path, to: &Path) -> Result<()> {
    std::fs::rename(from, to)
        .with_context(|| format!("rename {} -> {}", from.display(), to.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let d = std::env::temp_dir().join(format!(
            "pockettts_gui_{}_{}_{}",
            std::process::id(),
            tag,
            nanos
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn write_exclusive_refuses_occupied_name() {
        let d = tmpdir("excl");
        let p = d.join("occupied.json");
        std::fs::write(&p, b"original").unwrap();
        // create_new: занятое имя — отказ, существующее содержимое не трогаем
        let err = write_exclusive(&p, b"new content").unwrap_err();
        assert!(format!("{err:#}").contains("create_new"), "{err:#}");
        assert_eq!(std::fs::read(&p).unwrap(), b"original");
        // новое имя — успешно
        let fresh = d.join("fresh.json");
        write_exclusive(&fresh, b"created").unwrap();
        assert_eq!(std::fs::read(&fresh).unwrap(), b"created");
    }

    #[test]
    fn round_trip_preserves_unknown_keys() {
        let d = tmpdir("rt");
        let p = d.join("s.json");
        // исходный конфиг с неизвестными ключами (будущая версия/руками)
        let src = r#"{
            "temperature": 0.5,
            "future_key": {"nested": [1, 2, 3]},
            "another_unknown": "значение",
            "workers": 3
        }"#;
        std::fs::write(&p, src).unwrap();
        let s = load_settings(&p).unwrap();
        assert_eq!(s.temperature, 0.5);
        assert_eq!(s.workers, Some(3));
        assert!(s.extra.contains_key("future_key"));
        assert!(s.extra.contains_key("another_unknown"));
        // изменить известное, сохранить, загрузить: всё на месте
        let mut s = GuiSettings {
            temperature: 0.7,
            model: ModelChoice::Fast,
            ..s
        };
        s.workers = Some(3);
        save_settings(&s, &p).unwrap();
        let s2 = load_settings(&p).unwrap();
        assert_eq!(s2.temperature, 0.7);
        assert_eq!(s2.model, ModelChoice::Fast);
        assert_eq!(s2.workers, Some(3));
        // состояния свёрток переживают save/load (регрессия G1-фикса №3)
        let s = GuiSettings {
            source_open: false,
            model_open: false,
            gen_open: true,
            pauses_open: false,
            out_open: true,
            ..s2.clone()
        };
        save_settings(&s, &p).unwrap();
        let s3 = load_settings(&p).unwrap();
        assert!(!s3.source_open);
        assert!(!s3.model_open);
        assert!(s3.gen_open);
        assert!(!s3.pauses_open);
        assert!(s3.out_open);
        assert_eq!(
            s2.extra.get("future_key"),
            s.extra.get("future_key"),
            "неизвестный ключ пережил round-trip без изменений"
        );
        assert_eq!(
            s2.extra.get("another_unknown"),
            s.extra.get("another_unknown")
        );
    }

    #[test]
    fn save_failure_keeps_previous_valid_file() {
        let d = tmpdir("fail");
        let p = d.join("s.json");
        let s = GuiSettings {
            temperature: 0.4,
            ..Default::default()
        };
        save_settings(&s, &p).unwrap();
        let before = std::fs::read_to_string(&p).unwrap();
        // сбой сериализации эмулировать сложно (все поля сериализуемы);
        // проверяем обратное: повторная валидная запись не разрушает файл,
        // а временных файлов после успеха не остаётся
        let s = GuiSettings {
            temperature: 0.6,
            ..s
        };
        save_settings(&s, &p).unwrap();
        let after = std::fs::read_to_string(&p).unwrap();
        assert_ne!(before, after);
        assert!(after.contains("0.6"));
        let leftovers: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains("tmp."))
            .collect();
        assert!(leftovers.is_empty(), "tmp убраны после успеха");
    }

    /// G6.3: INT8-варианты модели сериализуются однозначно и переживают
    /// round-trip; старые значения "Fast"/"Slow"/"Custom" загружаются как
    /// прежде (FP32); поле отсутствует в старом конфиге → дефолт (FP32).
    #[test]
    fn model_choice_int8_roundtrip_and_legacy() {
        let d = tmpdir("model_int8");
        let p = d.join("s.json");
        for (choice, json_value) in [
            (ModelChoice::Fast, "\"Fast\""),
            (ModelChoice::Slow, "\"Slow\""),
            (ModelChoice::FastInt8, "\"FastInt8\""),
            (ModelChoice::SlowInt8, "\"SlowInt8\""),
            (ModelChoice::Custom, "\"Custom\""),
        ] {
            let s = GuiSettings {
                model: choice,
                ..Default::default()
            };
            save_settings(&s, &p).unwrap();
            let raw = std::fs::read_to_string(&p).unwrap();
            assert!(
                raw.contains(&format!("\"model\": {json_value}")),
                "{choice:?}: {raw}"
            );
            let s2 = load_settings(&p).unwrap();
            assert_eq!(s2.model, choice, "{choice:?}");
        }
        // старый конфиг со значением "Slow" — без правки файла
        std::fs::write(&p, r#"{"model": "Slow", "theme_dark": true}"#).unwrap();
        let s = load_settings(&p).unwrap();
        assert_eq!(s.model, ModelChoice::Slow);
        assert_eq!(s.model.precision(), shtorm_engine::ModelPrecision::Fp32);
        assert!(s.theme_dark, "соседние ключи не потеряны");
        // конфиг вообще без поля model → дефолт (FP32)
        std::fs::write(&p, r#"{"threads": 4}"#).unwrap();
        let s = load_settings(&p).unwrap();
        assert_eq!(s.model, ModelChoice::Slow, "дефолт — Slow FP32");
        assert_eq!(s.model.precision(), shtorm_engine::ModelPrecision::Fp32);
        // точность каждого варианта
        assert_eq!(
            ModelChoice::FastInt8.precision(),
            shtorm_engine::ModelPrecision::Int8
        );
        assert_eq!(
            ModelChoice::SlowInt8.precision(),
            shtorm_engine::ModelPrecision::Int8
        );
        assert_eq!(
            ModelChoice::Fast.precision(),
            shtorm_engine::ModelPrecision::Fp32
        );
        assert_eq!(
            ModelChoice::Slow.precision(),
            shtorm_engine::ModelPrecision::Fp32
        );
        assert_eq!(
            ModelChoice::Custom.precision(),
            shtorm_engine::ModelPrecision::Fp32
        );
        // подкаталоги: INT8-варианты делят каталог с FP32-вариантами
        assert_eq!(ModelChoice::FastInt8.sub_dir(), Some("ru-v2-fast"));
        assert_eq!(ModelChoice::SlowInt8.sub_dir(), Some("ru-v2-slow"));
        assert_eq!(ModelChoice::Fast.sub_dir(), Some("ru-v2-fast"));
        assert_eq!(ModelChoice::Custom.sub_dir(), None);
        // метки списка уникальны (видны пользователю в одном комбобоксе)
        let labels = [
            ModelChoice::Fast.label(),
            ModelChoice::FastInt8.label(),
            ModelChoice::Slow.label(),
            ModelChoice::SlowInt8.label(),
            ModelChoice::Custom.label(),
        ];
        let mut sorted = labels.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), labels.len(), "метки дублируются: {labels:?}");
    }

    /// Пресет выбирается по формату: MP3 и Opus не делят одно поле и не
    /// подменяют друг друга при переключении формата.
    #[test]
    fn preset_follows_format_without_fallback() {
        let mut s = GuiSettings {
            format: OutputFormatChoice::Mp3,
            ..Default::default()
        };
        assert_eq!(s.preset_for_format(), "-V2 (Высокое)");
        s.format = OutputFormatChoice::Opus;
        assert_eq!(s.preset_for_format(), "opus 64k");
        s.format = OutputFormatChoice::Wav;
        assert_eq!(s.preset_for_format(), "");
        // правка MP3-пресета не влияет на Opus и наоборот
        s.format = OutputFormatChoice::Mp3;
        s.mp3_preset = "128k".into();
        s.format = OutputFormatChoice::Opus;
        assert_eq!(s.preset_for_format(), "opus 64k");
        s.opus_preset = "opus 32k".into();
        s.format = OutputFormatChoice::Mp3;
        assert_eq!(s.preset_for_format(), "128k");
    }

    #[test]
    fn effective_workers_default_and_manual_override() {
        let s = GuiSettings::default();
        assert_eq!(s.effective_workers(), 2);
        let s = GuiSettings {
            workers: Some(4),
            ..s
        };
        assert_eq!(s.effective_workers(), 4, "ручной выбор не перезаписывается");
    }

    // ============ G4.1: настройки EOS ============

    /// Дефолты новой конфигурации — значения teratts-android: явное число
    /// Fixed(-4.0) (без варианта «Авто») и Fixed(5)/Fixed(3) (не None!).
    #[test]
    fn eos_defaults_are_teratts_android_values() {
        let s = GuiSettings::default();
        assert_eq!(s.eos_threshold, EosThresholdSetting::Fixed(-4.0));
        assert_eq!(s.eos_threshold.value(), -4.0);
        assert_eq!(s.eos_tail_short, EosTail::Fixed(5));
        assert_eq!(s.eos_tail_long, EosTail::Fixed(3));
        assert_ne!(s.eos_tail_short, EosTail::Default, "явные 5/3, не None");
    }

    /// Старый конфиг G1–G4 (числовой eos_threshold, нет новых ключей)
    /// загружается: порог → Fixed(старое число), хвосты → новые дефолты 5/3.
    #[test]
    fn eos_migration_from_old_config() {
        let d = tmpdir("eos_mig");
        let p = d.join("s.json");
        std::fs::write(&p, r#"{"temperature": 0.4, "eos_threshold": -3.5}"#).unwrap();
        let s = load_settings(&p).unwrap();
        assert_eq!(s.eos_threshold, EosThresholdSetting::Fixed(-3.5));
        assert_eq!(s.eos_tail_short, EosTail::Fixed(5), "нет ключа → дефолт 5");
        assert_eq!(s.eos_tail_long, EosTail::Fixed(3), "нет ключа → дефолт 3");
        // старый −4.0 тоже просто число: без скрытых преобразований
        std::fs::write(&p, r#"{"eos_threshold": -4.0}"#).unwrap();
        assert_eq!(
            load_settings(&p).unwrap().eos_threshold,
            EosThresholdSetting::Fixed(-4.0)
        );
        // G5: старое строковое "auto" мигрирует в число −4.0, а не в Auto
        std::fs::write(&p, r#"{"eos_threshold": "auto"}"#).unwrap();
        let s = load_settings(&p).unwrap();
        assert_eq!(s.eos_threshold, EosThresholdSetting::Fixed(-4.0));
        // при следующем сохранении значение записывается числом
        save_settings(&s, &p).unwrap();
        let raw = std::fs::read_to_string(&p).unwrap();
        assert!(!raw.contains("\"auto\""), "{raw}");
        assert!(raw.contains("\"eos_threshold\": -4.0"), "{raw}");
        // невалидный хвост (за диапазоном) — честная ошибка разбора
        std::fs::write(&p, r#"{"eos_tail_short": 99}"#).unwrap();
        assert!(load_settings(&p).is_err());
    }

    /// Round-trip новых значений: числовой порог −4.0, «none»/0/10
    /// сохраняются как есть (None ≠ 0 в JSON: "none" против числа),
    /// unknown-ключи не теряются. Строка "auto" в новых конфигах не пишется.
    #[test]
    fn eos_settings_round_trip_distinct_states() {
        let d = tmpdir("eos_rt");
        let p = d.join("s.json");
        let s = GuiSettings {
            eos_threshold: EosThresholdSetting::Fixed(-4.0),
            eos_tail_short: EosTail::Default,
            eos_tail_long: EosTail::Fixed(0),
            ..Default::default()
        };
        save_settings(&s, &p).unwrap();
        let raw = std::fs::read_to_string(&p).unwrap();
        assert!(!raw.contains("\"auto\""), "{raw}");
        assert!(raw.contains("\"eos_threshold\": -4.0"), "{raw}");
        assert!(raw.contains("\"none\""), "None — строка, не число: {raw}");
        assert!(raw.contains("\"eos_tail_long\": 0"), "{raw}");
        let s2 = load_settings(&p).unwrap();
        assert_eq!(s2.eos_threshold, EosThresholdSetting::Fixed(-4.0));
        assert_eq!(s2.eos_tail_short, EosTail::Default);
        assert_eq!(s2.eos_tail_long, EosTail::Fixed(0));
        assert_ne!(s2.eos_tail_short, s2.eos_tail_long, "None ≠ Fixed(0)");
        // числовой порог тоже проходит круг
        let s = GuiSettings {
            eos_threshold: EosThresholdSetting::Fixed(0.5),
            eos_tail_short: EosTail::Fixed(10),
            eos_tail_long: EosTail::Fixed(1),
            ..Default::default()
        };
        save_settings(&s, &p).unwrap();
        let s3 = load_settings(&p).unwrap();
        assert_eq!(s3.eos_threshold, EosThresholdSetting::Fixed(0.5));
        assert_eq!(s3.eos_tail_short, EosTail::Fixed(10));
        assert_eq!(s3.eos_tail_long, EosTail::Fixed(1));
    }

    /// G5: overwrite_existing по умолчанию выключен; ключ переживает
    /// round-trip, а старый конфиг без ключа читается как false.
    #[test]
    fn overwrite_existing_default_off_and_round_trip() {
        assert!(!GuiSettings::default().overwrite_existing);
        let d = tmpdir("overwrite");
        let p = d.join("s.json");
        let s = GuiSettings {
            overwrite_existing: true,
            ..Default::default()
        };
        save_settings(&s, &p).unwrap();
        let raw = std::fs::read_to_string(&p).unwrap();
        assert!(raw.contains("\"overwrite_existing\": true"), "{raw}");
        assert!(load_settings(&p).unwrap().overwrite_existing);
        std::fs::write(&p, r#"{"temperature": 0.4}"#).unwrap();
        assert!(
            !load_settings(&p).unwrap().overwrite_existing,
            "старый конфиг без ключа — защита включена"
        );
    }

    /// G6.6: дефолт параллельной обработки — «Оптимальный» 1×2/F2/T4;
    /// конфигурация переживает round-trip; удалённые ключи старых конфигов
    /// (device/parallel_cuda) сохраняются в extra.
    #[test]
    fn parallel_settings_default_and_round_trip() {
        let def = GuiSettings::default();
        assert_eq!(def.parallel_cpu, ParallelSettings::default());
        assert_eq!(def.parallel_cpu.profile, ParallelProfile::Optimal);
        let d = tmpdir("par_rt");
        let p = d.join("s.json");
        let s = GuiSettings {
            parallel_cpu: ParallelSettings {
                profile: ParallelProfile::Custom,
                processes: 2,
                workers_per_process: 1,
                max_concurrent_chunks: 2,
                ort_threads: 4,
            },
            ..Default::default()
        };
        save_settings(&s, &p).unwrap();
        let s2 = load_settings(&p).unwrap();
        assert_eq!(s2.parallel_cpu, s.parallel_cpu, "round-trip");
        // старый конфиг без новых ключей — дефолт «Оптимальный»; удалённые
        // cuda-ключи старых конфигов переживают round-trip в extra
        std::fs::write(
            &p,
            r#"{"temperature": 0.4, "device": "Cuda", "parallel_cuda": {"processes": 2, "workers_per_process": 2, "max_concurrent_chunks": 4, "ort_threads": 4, "profile": "Productive"}}"#,
        )
        .unwrap();
        let s4 = load_settings(&p).unwrap();
        assert_eq!(s4.temperature, 0.4);
        assert_eq!(s4.parallel_cpu, ParallelSettings::default());
        assert!(
            s4.extra.contains_key("parallel_cuda"),
            "легаси-ключ живёт в extra: {:?}",
            s4.extra.keys()
        );
        assert!(s4.extra.contains_key("device"));
    }

    /// G6.8: клампы по аппаратным лимитам (подставные характеристики —
    /// детерминированно, ТЗ §11.1): C ≤ P×W; P×W ≤ N; T ≤ 16.
    #[test]
    fn parallel_clamp_limits() {
        let caps = crate::hwlimits::HardwareCapabilities::new(8, None, None);
        let mut ps = ParallelSettings {
            profile: ParallelProfile::Custom,
            processes: 9,
            workers_per_process: 8,
            max_concurrent_chunks: 99,
            ort_threads: 32,
        };
        ps.clamp_to(&caps);
        // P ≤ 8; W ≤ floor(8/8)=1; C ≤ P×W=8; T ≤ 16
        assert_eq!((ps.processes, ps.workers_per_process), (8, 1));
        assert_eq!(ps.max_concurrent_chunks, 8);
        assert_eq!(ps.ort_threads, 16);
        // на мощной машине (N=64) те же 9×8 почти влезают: W ≤ floor(64/9)=7
        let big = crate::hwlimits::HardwareCapabilities::new(64, None, None);
        let mut ps = ParallelSettings {
            profile: ParallelProfile::Custom,
            processes: 9,
            workers_per_process: 8,
            max_concurrent_chunks: 99,
            ort_threads: 32,
        };
        assert!(ps.clamp_to(&big), "скорректировано");
        assert_eq!((ps.processes, ps.workers_per_process), (9, 7));
        assert_eq!(ps.max_concurrent_chunks, 63, "C ≤ 9×7");
        // C меньше P×W — легальная конфигурация, хранится как есть
        let caps = crate::hwlimits::HardwareCapabilities::new(8, None, None);
        let mut ps = ParallelSettings {
            profile: ParallelProfile::Custom,
            processes: 2,
            workers_per_process: 2,
            max_concurrent_chunks: 2,
            ort_threads: 4,
        };
        assert!(!ps.clamp_to(&caps), "значения уже допустимы");
        assert_eq!(ps.max_concurrent_chunks, 2);
        assert_eq!(ps.total_pockets(), 4);
        // повреждённый конфиг не переполняется и не аварийно
        let mut s = GuiSettings::default();
        s.parallel_cpu.processes = u32::MAX;
        assert!(s.parallel_cpu.clamp_to(&caps));
        assert_eq!(s.parallel_cpu.processes, 8, "P зажат N=8");
        // возврат clamped(): параллельная секция скорректирована
        let mut s = GuiSettings::default();
        s.parallel_cpu.processes = 77;
        assert!(s.clamped());
        let mut s = GuiSettings::default();
        assert!(!s.clamped(), "дефолт уже допустим");
    }

    /// R14: неизвестные ключи ВНУТРИ parallel_cpu переживают load+save
    /// (как top-level extra); служебное поле parallel_extra в JSON не
    /// попадает.
    #[test]
    fn nested_unknown_parallel_keys_round_trip() {
        let d = tmpdir("par_extra");
        let src = d.join("in.json");
        let raw = serde_json::json!({
            "parallel_cpu": {
                "profile": "Custom",
                "processes": 1,
                "workers_per_process": 1,
                "max_concurrent_chunks": 1,
                "ort_threads": 2,
                "future_field": {"x": 1},
                "another": "keep"
            },
            "temperature": 0.5
        });
        std::fs::write(&src, serde_json::to_vec_pretty(&raw).unwrap()).unwrap();
        let s = load_settings(&src).unwrap();
        assert_eq!(s.parallel_extra.len(), 2, "{:?}", s.parallel_extra);
        assert_eq!(
            s.parallel_extra.get("future_field"),
            Some(&serde_json::json!({"x": 1}))
        );
        let out = d.join("out.json");
        save_settings(&s, &out).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
        assert_eq!(
            v["parallel_cpu"]["future_field"],
            serde_json::json!({"x": 1})
        );
        assert_eq!(v["parallel_cpu"]["another"], "keep");
        assert!(
            v.get("parallel_extra").is_none(),
            "служебное поле не сериализуется: {v}"
        );
        let s2 = load_settings(&out).unwrap();
        assert_eq!(s2.parallel_extra, s.parallel_extra);
    }

    /// G6.10: единая функция пресетов — цель, model/precision,
    /// экстраполяция N и legacy-профиль.
    #[test]
    fn g610_profile_selection_rules() {
        let sixteen = Some(16 * 1024);
        let caps8 = crate::hwlimits::HardwareCapabilities::new(8, sixteen, sixteen);
        let fast = ModelChoice::Fast;
        let opt = ParallelSettings::select_preset(ParallelProfile::Optimal, fast, &caps8)
            .expect("авто-профиль");
        assert_eq!(
            (
                opt.settings.processes,
                opt.settings.workers_per_process,
                opt.settings.max_concurrent_chunks,
                opt.settings.ort_threads
            ),
            (1, 2, 2, 2)
        );
        assert!(opt.reasons.is_empty(), "{:?}", opt.reasons);
        assert_eq!(opt.settings, opt.target);
        // G6.10 matched: Fast INT8 T=3 (T4 медленнее на ≈13.5%).
        let opt_i8 = ParallelSettings::select_preset(
            ParallelProfile::Optimal,
            ModelChoice::FastInt8,
            &caps8,
        )
        .unwrap();
        assert_eq!(
            (
                opt_i8.settings.workers_per_process,
                opt_i8.settings.ort_threads
            ),
            (2, 3)
        );
        // PR №5: Productive = максимум измеренной медианной throughput;
        // измеренная точка N=8 для Fast FP32 — W4/T2.
        let prod = ParallelSettings::select_preset(ParallelProfile::Productive, fast, &caps8)
            .expect("авто-профиль");
        assert_eq!(
            (
                prod.settings.processes,
                prod.settings.workers_per_process,
                prod.settings.max_concurrent_chunks,
                prod.settings.ort_threads
            ),
            (1, 4, 4, 2),
            "Fast FP32 Productive N=8: W4/T2 (PR №5)"
        );
        assert!(prod.reasons.iter().any(|r| r.contains("N=8")));
        let prod_i8 = ParallelSettings::select_preset(
            ParallelProfile::Productive,
            ModelChoice::FastInt8,
            &caps8,
        )
        .unwrap();
        assert_eq!(
            (
                prod_i8.settings.workers_per_process,
                prod_i8.settings.max_concurrent_chunks,
                prod_i8.settings.ort_threads
            ),
            (4, 4, 4),
            "Fast INT8 Productive N=8: W4/T4 (PR №5)"
        );
        assert!(prod_i8.reasons.iter().any(|r| r.contains("N=8")));

        // Малое N: T не превышает N; W ≥ 1.
        let caps2 = crate::hwlimits::HardwareCapabilities::new(2, None, None);
        let opt2 = ParallelSettings::select_preset(ParallelProfile::Optimal, fast, &caps2).unwrap();
        assert_eq!(
            (opt2.settings.workers_per_process, opt2.settings.ort_threads),
            (1, 2)
        );
        let caps1 = crate::hwlimits::HardwareCapabilities::new(1, None, None);
        let prod1 =
            ParallelSettings::select_preset(ParallelProfile::Productive, fast, &caps1).unwrap();
        assert_eq!(
            (
                prod1.settings.workers_per_process,
                prod1.settings.ort_threads
            ),
            (1, 1)
        );

        // Оценка RAM (низкая, нулевая, неизвестная) НЕ влияет на цель:
        // эффективная конфигурация всегда равна цели (RAM ADVISORY HOTFIX).
        for avail in [Some(3 * 1024u64), Some(2381), Some(0), None] {
            let caps = crate::hwlimits::HardwareCapabilities::new(8, sixteen, avail);
            for (profile, model, w, t) in [
                (ParallelProfile::Optimal, fast, 2u32, 2u32),
                (ParallelProfile::Optimal, ModelChoice::FastInt8, 2, 3),
                (ParallelProfile::Productive, ModelChoice::FastInt8, 4, 4),
            ] {
                let sel = ParallelSettings::select_preset(profile, model, &caps).unwrap();
                assert_eq!(
                    (sel.settings.workers_per_process, sel.settings.ort_threads),
                    (w, t),
                    "available={avail:?} {profile:?} {model:?}"
                );
                assert_eq!(sel.settings, sel.target, "available={avail:?}",);
                assert!(!sel.diagnostics_line().contains("RAM"));
            }
        }

        // PR №5: Slow FP32/INT8 Productive различаются с Optimal; для
        // неизвестной модели (Custom) Productive=Optimal (консервативно).
        for (slow, opt_w, prod_w, prod_t) in [
            (ModelChoice::Slow, 1u32, 4u32, 2u32),
            (ModelChoice::SlowInt8, 2, 4, 2),
            (ModelChoice::Custom, 1, 1, 4),
        ] {
            let o =
                ParallelSettings::select_preset(ParallelProfile::Optimal, slow, &caps8).unwrap();
            assert_eq!(
                (o.target.workers_per_process, o.target.ort_threads),
                (opt_w, 4),
                "{slow:?}: Optimal не менялся"
            );
            let p =
                ParallelSettings::select_preset(ParallelProfile::Productive, slow, &caps8).unwrap();
            assert_eq!(
                (
                    p.target.processes,
                    p.target.workers_per_process,
                    p.target.max_concurrent_chunks,
                    p.target.ort_threads
                ),
                (1, prod_w, prod_w, prod_t),
                "{slow:?}: Productive PR №5"
            );
            assert_eq!(p.settings, p.target, "{slow:?}");
            if slow == ModelChoice::Custom {
                assert!(
                    p.reasons.iter().any(|r| r.contains("неизвестная модель")),
                    "{:?}",
                    p.reasons
                );
            } else {
                assert!(p.reasons.iter().any(|r| r.contains("N=8")));
            }
        }

        // PR №5: экстраполяция Productive W/T ∝ N от измеренной точки N=8
        // (потолки W≤4/T≤4; T не ниже заполнения ядер). N≠8 — не замеры.
        for (n, ow, ot, pw, pt) in [
            (10, 2, 4, 4, 3),
            (15, 3, 4, 4, 4),
            (18, 4, 4, 4, 4),
            (64, 4, 4, 4, 4),
        ] {
            let caps = crate::hwlimits::HardwareCapabilities::new(n, sixteen, sixteen);
            let o = ParallelSettings::select_preset(ParallelProfile::Optimal, fast, &caps).unwrap();
            let p =
                ParallelSettings::select_preset(ParallelProfile::Productive, fast, &caps).unwrap();
            assert_eq!(
                (o.target.workers_per_process, o.target.ort_threads),
                (ow, ot),
                "N={n} Optimal"
            );
            assert_eq!(
                (p.target.workers_per_process, p.target.ort_threads),
                (pw, pt),
                "N={n} Productive"
            );
            assert!(crate::hwlimits::is_within_cpu_limits(&o.settings, &caps));
            assert!(crate::hwlimits::is_within_cpu_limits(&p.settings, &caps));
        }
        let caps32 = crate::hwlimits::HardwareCapabilities::new(32, sixteen, sixteen);
        let p32 =
            ParallelSettings::select_preset(ParallelProfile::Productive, fast, &caps32).unwrap();
        assert_eq!(
            (
                p32.target.processes,
                p32.target.workers_per_process,
                p32.target.max_concurrent_chunks,
                p32.target.ort_threads
            ),
            (1, 4, 4, 4),
            "N=32 Productive — экстраполяция, потолок W4/T4"
        );
        assert!(p32.reasons.iter().any(|r| r.contains("N=32")));

        // PR №5: Fast INT8 Productive на больших N — потолок W4/T4.
        for (n, t) in [(10, 4), (15, 4), (18, 4), (32, 4), (64, 4)] {
            let caps = crate::hwlimits::HardwareCapabilities::new(n, sixteen, sixteen);
            let p = ParallelSettings::select_preset(
                ParallelProfile::Productive,
                ModelChoice::FastInt8,
                &caps,
            )
            .unwrap();
            assert_eq!(
                (p.target.workers_per_process, p.target.ort_threads),
                (4, t),
                "INT8 Productive N={n}"
            );
        }

        // Legacy-профиль: только точные старые canonical tuple.
        assert_eq!(
            ParallelSettings::default().legacy_profile_for_tuple(),
            ParallelProfile::Optimal
        );
        let old_prod = ParallelSettings {
            profile: ParallelProfile::Optimal,
            processes: 1,
            workers_per_process: 4,
            max_concurrent_chunks: 4,
            ort_threads: 1,
        };
        assert_eq!(
            old_prod.legacy_profile_for_tuple(),
            ParallelProfile::Productive
        );
        let manual = ParallelSettings {
            profile: ParallelProfile::Productive,
            processes: 2,
            workers_per_process: 2,
            max_concurrent_chunks: 4,
            ort_threads: 4,
        };
        assert_eq!(manual.legacy_profile_for_tuple(), ParallelProfile::Custom);
    }

    // ===== RAM ADVISORY HOTFIX (PR №3): профили не зависят от оценки RAM =====

    fn ramh_tuple(s: &ParallelSettings) -> (u32, u32, u32, u32) {
        (
            s.processes,
            s.workers_per_process,
            s.max_concurrent_chunks,
            s.ort_threads,
        )
    }

    /// §2: цель авто-профиля определяется CPU, моделью и точностью — НЕ
    /// мгновенной оценкой RAM. Даже при available = 2381 / 2867 / 0 МиБ /
    /// неизвестно профиль остаётся доступен, а выбор даёт ровно целевые
    /// значения (Fast FP32 Optimal W2/T2, Fast INT8 Productive W4/T4).
    #[test]
    fn ramh_profile_target_is_independent_of_ram_estimate() {
        let total = Some(16 * 1024);
        for avail in [Some(2381u64), Some(2867), Some(0), None] {
            let caps = crate::hwlimits::HardwareCapabilities::new(8, total, avail);
            let opt =
                ParallelSettings::select_preset(ParallelProfile::Optimal, ModelChoice::Fast, &caps)
                    .unwrap();
            assert_eq!(
                ramh_tuple(&opt.settings),
                (1, 2, 2, 2),
                "Fast FP32 Optimal, available={avail:?}"
            );
            assert_eq!(
                opt.settings, opt.target,
                "available={avail:?}: эффективная = цель"
            );
            assert_eq!(opt.settings.profile, ParallelProfile::Optimal);
            let prod_i8 = ParallelSettings::select_preset(
                ParallelProfile::Productive,
                ModelChoice::FastInt8,
                &caps,
            )
            .unwrap();
            assert_eq!(
                ramh_tuple(&prod_i8.settings),
                (1, 4, 4, 4),
                "Fast INT8 Productive, available={avail:?}"
            );
            assert_eq!(prod_i8.settings, prod_i8.target);
            assert_eq!(prod_i8.settings.profile, ParallelProfile::Productive);
            let opt_i8 = ParallelSettings::select_preset(
                ParallelProfile::Optimal,
                ModelChoice::FastInt8,
                &caps,
            )
            .unwrap();
            assert_eq!(ramh_tuple(&opt_i8.settings), (1, 2, 2, 3));
            for sel in [&opt, &prod_i8, &opt_i8] {
                let line = sel.diagnostics_line();
                for banned in ["недоступен", "не помещается", "RAM:"] {
                    assert!(
                        !line.contains(banned),
                        "available={avail:?}: «{banned}» только по оценке недопустимо: {line}"
                    );
                }
            }
        }
    }

    /// §2: first-run и смена модели применяют ЦЕЛЬ (CPU-valid) независимо от
    /// оценки RAM; сохранённые ручные настройки (Custom) не трогаются.
    #[test]
    fn ramh_first_run_and_model_change_apply_target_at_low_ram() {
        let low = crate::hwlimits::HardwareCapabilities::new(8, Some(16 * 1024), Some(2381));
        // FirstRun, Fast FP32: W2/T2, а не урезанный по оценке W1.
        let mut s = GuiSettings {
            model: ModelChoice::Fast,
            ..Default::default()
        };
        let sel = s.initialize_first_run_profile(&low).unwrap();
        assert_eq!(ramh_tuple(&s.parallel_cpu), (1, 2, 2, 2));
        assert!(
            !sel.diagnostics_line().contains("RAM"),
            "{}",
            sel.diagnostics_line()
        );
        // Смена модели при активном авто-профиле — цель новой модели/точности.
        let mut s = GuiSettings {
            model: ModelChoice::FastInt8,
            parallel_cpu: ParallelSettings {
                profile: ParallelProfile::Productive,
                processes: 1,
                workers_per_process: 2,
                max_concurrent_chunks: 2,
                ort_threads: 3,
            },
            ..Default::default()
        };
        assert!(s.apply_model_change_profile(ModelChoice::Fast, &low));
        assert_eq!(
            ramh_tuple(&s.parallel_cpu),
            (1, 4, 4, 4),
            "Fast INT8 Productive W4/T4 даже при оценке 2381 МиБ"
        );
        assert_eq!(s.parallel_cpu.profile, ParallelProfile::Productive);
        // Ручная конфигурация (Custom) при смене модели не пересчитывается.
        let mut custom = GuiSettings {
            model: ModelChoice::Fast,
            parallel_cpu: ParallelSettings {
                profile: ParallelProfile::Custom,
                processes: 2,
                workers_per_process: 1,
                max_concurrent_chunks: 2,
                ort_threads: 2,
            },
            ..Default::default()
        };
        custom.model = ModelChoice::SlowInt8;
        assert!(!custom.apply_model_change_profile(ModelChoice::Fast, &low));
        assert_eq!(ramh_tuple(&custom.parallel_cpu), (2, 1, 2, 2));
    }

    /// G6.10/D1 + RAM ADVISORY HOTFIX: FirstRun применяет актуальный Optimal
    /// один раз; низкая/нулевая/неизвестная оценка RAM цель НЕ урезает.
    #[test]
    fn g610_first_run_profile_ignores_ram_estimate() {
        let caps = crate::hwlimits::HardwareCapabilities::new(8, Some(16 * 1024), Some(16 * 1024));
        // Дефолтная модель приложения — Slow; её first-run профиль W1/T4.
        let mut default_model = GuiSettings::default();
        let sel_default = default_model
            .initialize_first_run_profile(&caps)
            .expect("Optimal");
        assert_eq!(
            (
                sel_default.settings.workers_per_process,
                sel_default.settings.ort_threads
            ),
            (1, 4),
            "default Slow first-run"
        );
        // Штатный Fast FP32 — новый Optimal W2/T2.
        let mut s = GuiSettings {
            model: ModelChoice::Fast,
            ..Default::default()
        };
        let sel = s.initialize_first_run_profile(&caps).expect("Optimal");
        assert_eq!(s.parallel_cpu.profile, ParallelProfile::Optimal);
        assert_eq!(
            ramh_tuple(&s.parallel_cpu),
            (1, 2, 2, 2),
            "новый Fast FP32 Optimal"
        );
        assert_eq!(sel.target, sel.settings);
        assert!(sel.reasons.is_empty(), "{:?}", sel.reasons);
        // Slow-модели при first-run используют свои правила.
        for (model, w) in [(ModelChoice::Slow, 1u32), (ModelChoice::SlowInt8, 2)] {
            let mut slow = GuiSettings {
                model,
                ..Default::default()
            };
            let sel_slow = slow.initialize_first_run_profile(&caps).unwrap();
            assert_eq!(
                (
                    sel_slow.settings.workers_per_process,
                    sel_slow.settings.ort_threads
                ),
                (w, 4),
                "{model:?}"
            );
        }
        // Низкая (2381 МиБ — жалоба v1.2) и нулевая оценка RAM: та же цель.
        for avail in [Some(2381u64), Some(0), None] {
            let low = crate::hwlimits::HardwareCapabilities::new(8, Some(16 * 1024), avail);
            let mut s_low = GuiSettings {
                model: ModelChoice::Fast,
                ..Default::default()
            };
            let sel_low = s_low.initialize_first_run_profile(&low).unwrap();
            assert_eq!(
                ramh_tuple(&s_low.parallel_cpu),
                (1, 2, 2, 2),
                "available={avail:?}: first-run не урезается по оценке RAM"
            );
            assert_eq!(sel_low.target, sel_low.settings);
            assert!(!sel_low.diagnostics_line().contains("RAM"), "{avail:?}");
        }
    }

    /// G6.10/D2 + RAM ADVISORY HOTFIX: цель Productive не зависит от оценки
    /// RAM — при любой доступной памяти применяется целевая конфигурация
    /// (Fast INT8 N=8: W4/T4, PR №5), а не «effective Optimal».
    #[test]
    fn g610_productive_target_independent_of_ram() {
        for avail in [
            Some(2200u64),
            Some(2900),
            Some(3600),
            Some(4300),
            Some(1500),
            Some(0),
            None,
        ] {
            let caps = crate::hwlimits::HardwareCapabilities::new(8, Some(16 * 1024), avail);
            let p = ParallelSettings::select_preset(
                ParallelProfile::Productive,
                ModelChoice::FastInt8,
                &caps,
            )
            .unwrap();
            assert_eq!(
                ramh_tuple(&p.settings),
                (1, 4, 4, 4),
                "available={avail:?}: целевой Productive применяется целиком"
            );
            assert_eq!(p.settings, p.target, "available={avail:?}");
            assert_eq!(p.settings.profile, ParallelProfile::Productive);
            assert!(
                !p.reasons
                    .iter()
                    .any(|r| r.contains("не помещается") || r.contains("RAM")),
                "available={avail:?}: {:?}",
                p.reasons
            );
        }
        // Другие N: Productive применяет СВОЮ цель, а не Optimal.
        for n in [2u32, 10, 15, 18, 32, 64] {
            let caps = crate::hwlimits::HardwareCapabilities::new(n, Some(16 * 1024), Some(2381));
            let p = ParallelSettings::select_preset(
                ParallelProfile::Productive,
                ModelChoice::FastInt8,
                &caps,
            )
            .unwrap();
            assert!(
                crate::hwlimits::is_within_cpu_limits(&p.settings, &caps),
                "N={n}"
            );
            if p.settings == p.target {
                assert_eq!(p.settings.profile, ParallelProfile::Productive, "N={n}");
            } else {
                // цель Productive превышает жёсткий CPU-предел → Optimal
                assert!(
                    p.reasons.iter().any(|r| r.contains("CPU")),
                    "N={n}: {:?}",
                    p.reasons
                );
            }
        }
        // Одноядерная машина: обе цели ограничены CPU-пределом W=1.
        let one = crate::hwlimits::HardwareCapabilities::new(1, Some(8 * 1024), Some(8 * 1024));
        let p =
            ParallelSettings::select_preset(ParallelProfile::Productive, ModelChoice::Fast, &one)
                .unwrap();
        assert_eq!(ramh_tuple(&p.settings), (1, 1, 1, 1), "N=1 Productive");
        assert!(crate::hwlimits::is_within_cpu_limits(&p.settings, &one));
    }

    /// G6.10: смена модели/точности пересчитывает ЦЕЛЬ активного
    /// авто-профиля; Custom и повторная смена той же модели не трогаются.
    #[test]
    fn g610_model_change_reapplies_target() {
        let caps = crate::hwlimits::HardwareCapabilities::new(10, Some(16 * 1024), Some(16 * 1024));
        let mut s = GuiSettings {
            model: ModelChoice::Slow,
            parallel_cpu: ParallelSettings {
                profile: ParallelProfile::Productive,
                processes: 1,
                workers_per_process: 4,
                max_concurrent_chunks: 4,
                ort_threads: 2,
            },
            ..Default::default()
        };
        assert!(s.apply_model_change_profile(ModelChoice::Fast, &caps));
        assert_eq!(
            (
                s.parallel_cpu.processes,
                s.parallel_cpu.workers_per_process,
                s.parallel_cpu.max_concurrent_chunks,
                s.parallel_cpu.ort_threads
            ),
            (1, 4, 4, 3),
            "Slow Productive N=10: экстраполяция W4/T3"
        );
        assert_eq!(s.parallel_cpu.profile, ParallelProfile::Productive);
        assert!(!s.apply_model_change_profile(ModelChoice::Slow, &caps));
        // Custom не пересчитывается.
        s.model = ModelChoice::Fast;
        s.parallel_cpu.profile = ParallelProfile::Custom;
        assert!(!s.apply_model_change_profile(ModelChoice::Slow, &caps));
        assert_eq!(s.parallel_cpu.workers_per_process, 4);
    }

    /// G6.10/D2 + RAM ADVISORY HOTFIX: смена модели при низкой оценке RAM
    /// применяет ЦЕЛЬ профиля новой модели/точности (не урезанную).
    #[test]
    fn g610_model_change_applies_target_at_low_ram() {
        let caps = crate::hwlimits::HardwareCapabilities::new(8, Some(16 * 1024), Some(2381));
        let mut s = GuiSettings {
            model: ModelChoice::FastInt8,
            parallel_cpu: ParallelSettings {
                profile: ParallelProfile::Productive,
                processes: 1,
                workers_per_process: 2,
                max_concurrent_chunks: 2,
                ort_threads: 3,
            },
            ..Default::default()
        };
        assert!(s.apply_model_change_profile(ModelChoice::Fast, &caps));
        assert_eq!(
            ramh_tuple(&s.parallel_cpu),
            (1, 4, 4, 4),
            "Fast INT8 Productive W4/T4 даже при оценке 2381 МиБ"
        );
        assert_eq!(s.parallel_cpu.profile, ParallelProfile::Productive);
        // Fast FP32 Productive — своя цель для N=8.
        s.model = ModelChoice::Fast;
        assert!(s.apply_model_change_profile(ModelChoice::FastInt8, &caps));
        let (w, t) = FAST_FP32_N8_PRODUCTIVE;
        assert_eq!(
            ramh_tuple(&s.parallel_cpu),
            (1, w, w, t),
            "Fast FP32 Productive N=8"
        );
        // Fast FP32 и Slow FP32 имеют одинаковую измеренную цель W4/T2,
        // поэтому без изменения параметров смена модели конфигурацию не
        // меняет. Проверяем применение цели после тестового изменения T.
        s.parallel_cpu.ort_threads = 1;
        s.model = ModelChoice::Slow;
        assert!(s.apply_model_change_profile(ModelChoice::Fast, &caps));
        assert_eq!(ramh_tuple(&s.parallel_cpu), (1, 4, 4, 2));
        assert_eq!(s.parallel_cpu.profile, ParallelProfile::Productive);
    }

    /// G6.10/R7: старый JSON без `profile` мигрирует по старым canonical
    /// tuple; Custom-параметры не переписываются; явный profile авторитетен.
    #[test]
    fn g610_legacy_profile_migration() {
        let d = tmpdir("g610_legacy_profile");
        let p = d.join("s.json");
        std::fs::write(
            &p,
            r#"{"parallel_cpu":{"processes":1,"workers_per_process":4,"max_concurrent_chunks":4,"ort_threads":1}}"#,
        )
        .unwrap();
        assert_eq!(
            load_settings(&p).unwrap().parallel_cpu.profile,
            ParallelProfile::Productive
        );
        std::fs::write(
            &p,
            r#"{"parallel_cpu":{"processes":2,"workers_per_process":2,"max_concurrent_chunks":4,"ort_threads":4}}"#,
        )
        .unwrap();
        let custom = load_settings(&p).unwrap();
        assert_eq!(custom.parallel_cpu.profile, ParallelProfile::Custom);
        assert_eq!(
            (
                custom.parallel_cpu.processes,
                custom.parallel_cpu.workers_per_process,
                custom.parallel_cpu.max_concurrent_chunks,
                custom.parallel_cpu.ort_threads
            ),
            (2, 2, 4, 4),
            "ручные значения сохранены"
        );
        // Явный profile не переопределяется tuple (намерение пользователя).
        std::fs::write(
            &p,
            r#"{"parallel_cpu":{"profile":"Optimal","processes":2,"workers_per_process":2,"max_concurrent_chunks":4,"ort_threads":4}}"#,
        )
        .unwrap();
        assert_eq!(
            load_settings(&p).unwrap().parallel_cpu.profile,
            ParallelProfile::Optimal
        );
    }

    /// G6.7.1: планируемое к загрузке число Pocket (P=1 → min(W,C);
    /// P>1 → все P×W независимо от C).
    #[test]
    fn planned_pockets_matches_pool_semantics() {
        let ps = |p: u32, w: u32, c: u32| ParallelSettings {
            profile: ParallelProfile::Custom,
            processes: p,
            workers_per_process: w,
            max_concurrent_chunks: c,
            ort_threads: 4,
        };
        // (P, W, C) -> планируемых Pocket
        for (p, w, c, want) in [
            (1u32, 4u32, 1u32, 1u32),
            (1, 4, 2, 2),
            (1, 4, 4, 4),
            (2, 2, 1, 4),
            (2, 2, 2, 4),
            (2, 2, 4, 4),
        ] {
            assert_eq!(ps(p, w, c).planned_pockets(), want, "P{p}×W{w} C{c}");
        }
    }

    /// G6.7.1: summary_line различает настроенное и планируемое число
    /// Pocket (однопроцессный пул при C < W) и не меняет компактную форму
    /// в остальных случаях.
    #[test]
    fn summary_line_distinguishes_planned_pockets() {
        let base = |p: u32, w: u32, c: u32| ParallelSettings {
            profile: ParallelProfile::Custom,
            processes: p,
            workers_per_process: w,
            max_concurrent_chunks: c,
            ort_threads: 4,
        };
        // P=1, W=4, C=1: настроено 4, будет загружен 1
        assert_eq!(
            base(1, 4, 1).summary_line(),
            "1 процесс · настроено 4 Pocket · будет загружен 1 Pocket · до 1 чанков · ORT 4"
        );
        // P=2, W=2, C=1: мультипроцесс — все 4 Pocket, компактная форма
        assert_eq!(
            base(2, 2, 1).summary_line(),
            "2 процесса · 4 Pocket · до 1 чанков · ORT 4"
        );
        // P=1, W=2, C=2: стандартная компактная строка
        assert_eq!(
            base(1, 2, 2).summary_line(),
            "1 процесс · 2 Pocket · до 2 чанков · ORT 4"
        );
    }

    /// G6.7: старый ключ `max_concurrent_files` (семантика файлов G6.6)
    /// загружается как стартовое значение `max_concurrent_chunks` (алиас);
    /// конфликт старого и нового ключей невозможен (новый приоритетен и
    /// переименовывает поле при сохранении).
    #[test]
    fn parallel_migration_files_to_chunks_alias() {
        let d = tmpdir("par_alias");
        let p = d.join("s.json");
        std::fs::write(
            &p,
            r#"{"parallel_cpu": {"profile": "Custom", "processes": 1,
                "workers_per_process": 2, "max_concurrent_files": 2,
                "ort_threads": 4}}"#,
        )
        .unwrap();
        let s = load_settings(&p).unwrap();
        assert_eq!(s.parallel_cpu.max_concurrent_chunks, 2, "F→C перенос");
        assert_eq!(s.parallel_cpu.processes, 1);
        // повторный save пишет только новый ключ
        save_settings(&s, &p).unwrap();
        let raw = std::fs::read_to_string(&p).unwrap();
        assert!(raw.contains("max_concurrent_chunks"), "{raw}");
        assert!(!raw.contains("max_concurrent_files"), "{raw}");
        // новый ключ в конфиге не затирается старым (проверка «конфликта»)
        std::fs::write(
            &p,
            r#"{"parallel_cpu": {"profile": "Custom", "processes": 1,
                "workers_per_process": 4, "max_concurrent_files": 1,
                "max_concurrent_chunks": 3, "ort_threads": 4}}"#,
        )
        .unwrap();
        let s = load_settings(&p).unwrap();
        assert_eq!(
            s.parallel_cpu.max_concurrent_chunks, 3,
            "новый ключ приоритетен"
        );
    }

    #[test]
    fn theme_default_dark_and_round_trip() {
        assert!(GuiSettings::default().theme_dark);
        let d = tmpdir("theme");
        let p = d.join("s.json");
        let s = GuiSettings {
            theme_dark: false,
            ..Default::default()
        };
        save_settings(&s, &p).unwrap();
        assert!(!load_settings(&p).unwrap().theme_dark);
        std::fs::write(&p, r#"{"temperature": 0.4}"#).unwrap();
        assert!(
            load_settings(&p).unwrap().theme_dark,
            "старый конфиг без ключа — тёмная тема"
        );
    }

    /// G7: режим чанкования — сериализация/миграция/независимость значений.
    #[test]
    fn chunking_mode_round_trip_both_modes() {
        let d = tmpdir("chunk_rt");
        let p = d.join("s.json");
        // standard + max_tokens 50
        let s = GuiSettings::default();
        assert_eq!(s.chunking_mode, ChunkingMode::Standard);
        assert_eq!(s.max_chunk_chars, 150);
        save_settings(&s, &p).unwrap();
        let raw = std::fs::read_to_string(&p).unwrap();
        assert!(raw.contains("\"chunking_mode\": \"standard\""), "{raw}");
        assert!(raw.contains("\"max_chunk_chars\": 150"), "{raw}");
        assert_eq!(
            load_settings(&p).unwrap().chunking_mode,
            ChunkingMode::Standard
        );
        // teratts_android + 180
        let s = GuiSettings {
            chunking_mode: ChunkingMode::TeraTtsAndroid,
            max_chunk_chars: 180,
            ..Default::default()
        };
        save_settings(&s, &p).unwrap();
        let raw = std::fs::read_to_string(&p).unwrap();
        assert!(
            raw.contains("\"chunking_mode\": \"teratts_android\""),
            "{raw}"
        );
        let back = load_settings(&p).unwrap();
        assert_eq!(back.chunking_mode, ChunkingMode::TeraTtsAndroid);
        assert_eq!(back.max_chunk_chars, 180);
    }

    #[test]
    fn chunking_mode_old_config_defaults_standard() {
        let d = tmpdir("chunk_old");
        let p = d.join("s.json");
        // старый конфиг без новых ключей: Standard/150, ошибок нет, прочие
        // настройки сохранены
        std::fs::write(
            &p,
            r#"{"temperature": 0.6, "max_tokens": 50, "pause_scale": 1.2}"#,
        )
        .unwrap();
        let s = load_settings(&p).unwrap();
        assert_eq!(s.chunking_mode, ChunkingMode::Standard);
        assert_eq!(s.max_chunk_chars, 150);
        assert_eq!(s.temperature, 0.6);
        assert_eq!(s.max_tokens, 50);
        assert_eq!(s.pause_scale, 1.2);
    }

    #[test]
    fn chunking_mode_unknown_value_is_error_not_substitution() {
        let d = tmpdir("chunk_bad");
        let p = d.join("s.json");
        for bad in ["terattsandroid", "android", "TeraTtsAndroid"] {
            std::fs::write(&p, format!("{{\"chunking_mode\": \"{bad}\"}}")).unwrap();
            let err = load_settings(&p);
            assert!(
                err.is_err(),
                "{bad} не должен читаться (молчаливая подмена запрещена)"
            );
        }
    }

    #[test]
    fn chunking_mode_switch_keeps_both_values_independent() {
        // сценарий задания: Standard(50) → Android(180) → save/load →
        // Standard → max_tokens всё ещё 50 → Android → 180 на месте
        let d = tmpdir("chunk_switch");
        let p = d.join("s.json");
        let mut s = GuiSettings {
            max_tokens: 50,
            chunking_mode: ChunkingMode::Standard,
            ..Default::default()
        };
        s.chunking_mode = ChunkingMode::TeraTtsAndroid;
        s.max_chunk_chars = 180;
        save_settings(&s, &p).unwrap();
        let mut s = load_settings(&p).unwrap();
        assert_eq!(s.max_chunk_chars, 180);
        s.chunking_mode = ChunkingMode::Standard;
        save_settings(&s, &p).unwrap();
        let s = load_settings(&p).unwrap();
        assert_eq!(s.chunking_mode, ChunkingMode::Standard);
        assert_eq!(s.max_tokens, 50, "max_tokens не пересчитывается");
        assert_eq!(
            s.max_chunk_chars, 180,
            "max_chunk_chars пережил возврат в Standard"
        );
    }

    /// clamped() не разрушает состояния: устаревший «Авто» и None остаются
    /// собой, Fixed зажимается в допустимый диапазон.
    #[test]
    fn eos_clamped_preserves_auto_and_none() {
        let mut s = GuiSettings {
            eos_threshold: EosThresholdSetting::Auto,
            eos_tail_short: EosTail::Default,
            eos_tail_long: EosTail::Fixed(99),
            ..Default::default()
        };
        s.clamped();
        assert_eq!(s.eos_threshold, EosThresholdSetting::Auto);
        assert_eq!(s.eos_tail_short, EosTail::Default);
        assert_eq!(s.eos_tail_long, EosTail::Fixed(10), "99 → 10");
        let mut s = GuiSettings {
            eos_threshold: EosThresholdSetting::Fixed(55.0),
            eos_tail_long: EosTail::Fixed(0),
            ..s
        };
        s.clamped();
        assert_eq!(s.eos_threshold, EosThresholdSetting::Fixed(20.0));
        assert_eq!(s.eos_tail_long, EosTail::Fixed(0), "0 — легальное значение");
    }

    // ============ bundle runtime-дефолты (macOS .app) ============

    /// Bundle: прежний дефолт `output` и пусто → Documents; явный выбор
    /// пользователя (абсолютный или иной относительный путь) не меняется.
    #[test]
    fn bundle_runtime_defaults_output_dir() {
        let doc = PathBuf::from("/Users/тест/Documents/PocketTTS-GUI-Rust/Output");
        // пусто → Documents
        let mut s = GuiSettings {
            out_dir: String::new(),
            ..Default::default()
        };
        assert!(apply_bundle_runtime_defaults_with(true, Some(&doc), &mut s));
        assert_eq!(s.out_dir, doc.display().to_string());
        // прежний относительный дефолт → Documents (в bundle он разрешался
        // бы внутрь Contents/MacOS)
        let mut s = GuiSettings {
            out_dir: "output".into(),
            ..Default::default()
        };
        assert!(apply_bundle_runtime_defaults_with(true, Some(&doc), &mut s));
        assert_eq!(s.out_dir, doc.display().to_string());
        // явный пользовательский путь — неприкосновенен
        for kept in ["/Users/тест/Audiobooks", "my_out", "  /Volumes/T7/out  "] {
            let mut s = GuiSettings {
                out_dir: kept.into(),
                ..Default::default()
            };
            assert!(!apply_bundle_runtime_defaults_with(
                true,
                Some(&doc),
                &mut s
            ));
            assert_eq!(s.out_dir, kept, "пользовательский путь изменён");
        }
        // dev-режим — никаких подстановок
        let mut s = GuiSettings {
            out_dir: "output".into(),
            ..Default::default()
        };
        assert!(!apply_bundle_runtime_defaults_with(
            false,
            Some(&doc),
            &mut s
        ));
        assert_eq!(s.out_dir, "output");
    }
}
