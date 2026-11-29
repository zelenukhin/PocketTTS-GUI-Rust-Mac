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
/// автоматически). Фиксированные потолки (P≤2, W≤2, P×W≤4) сняты;
/// RAM-допуск (оценка + резерв) — `hwlimits::ram_admission`, проверяется
/// в GUI предупреждением и повторно перед запуском задания.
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

    /// G6.10: единая ЧИСТАЯ функция выбора автоматического профиля.
    /// Входы — намерение пользователя (`Optimal`/`Productive`), модель
    /// (Fast/Slow и точность) и реальные caps (N, RAM). P>1 автоматические
    /// профили не выбирают: контролируемые matched-серии M1 не показали
    /// устойчивого преимущества IPC-топологий; ручной режим P>1 не ограничен.
    ///
    /// Целевые значения (до RAM-ограничения):
    /// - Optimal: W = clamp(floor(N/4), 1, 4), C=W;
    ///   Fast FP32 — T2 на измеренном N=8, иначе T=clamp(N,1,4);
    ///   Fast INT8 — T=clamp(N,1,3); Slow/Custom — T=clamp(N,1,4);
    /// - Productive: W_prod = max(W_opt, clamp(floor(N/2), 1, 4)),
    ///   T = clamp(N/W_prod, 1, T_cap), T_cap=3 для INT8 и 4 иначе.
    ///
    /// Измеренные исключения N=8 (M1, 16 ГиБ): Fast INT8 Productive —
    /// W4/T2 (+14% throughput, RTF −12.3%, 3/3 блока); Fast FP32 Productive =
    /// Optimal (3P/4P не допускались, ≥10% нет); Slow FP32/Custom —
    /// W1/T4 (2P/T4 throughput +9.5% <10% при худших TTFC/RAM), Slow INT8 — W2/T4
    /// (+35% против 1P/T4); для Slow Productive=Optimal. Для остальных N —
    /// общие формулы, явная экстраполяция, не обещание оптимальности.
    ///
    /// W дополнительно ограничивается RAM (`available - RAM_RESERVE_MB`):
    /// target остаётся целью, `settings` — эффективной конфигурацией.
    /// Если целевой Productive урезан по RAM/CPU, эффективной становится
    /// конфигурация Optimal (с его T): промежуточный W/T не подтверждён
    /// matched-данными; profile остаётся Productive, target виден в
    /// диагностике. Если даже 1 Pocket не помещается, `available=false`;
    /// профиль не объявляется доступным (запуск всё равно проверит RAM).
    pub fn select_preset(
        profile: ParallelProfile,
        model: ModelChoice,
        caps: &crate::hwlimits::HardwareCapabilities,
    ) -> Option<PresetSelection> {
        if profile == ParallelProfile::Custom {
            return None;
        }
        let n = caps.logical_cpus.max(1);
        let precision = model.precision();
        let fast = matches!(model, ModelChoice::Fast | ModelChoice::FastInt8);
        let w_opt = (n / 4).clamp(1, 4);
        let w_prod = w_opt.max((n / 2).clamp(1, 4));
        let fast_int8 = matches!(model, ModelChoice::FastInt8);
        let fast_fp32 = matches!(model, ModelChoice::Fast);
        let slow_int8 = matches!(model, ModelChoice::SlowInt8);
        // G6.10 matched N=8:
        // - Fast FP32: T2 при 2P равен T4 по throughput (0.3679/0.3676),
        //   но TTFC 5.94/8.07 c и CPU ниже; 1P-фолбэк T2 уступает T4 4.6%
        //   (<10%). Для N!=8 — T=clamp(N,1,4).
        // - Fast INT8: T3 (1P +13.5%, 2P ≈T4 при меньшем CPU).
        // - Slow/Custom: T4.
        let t_cap = if fast_int8 { 3 } else { 4 };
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
            ParallelProfile::Productive if !fast => {
                reasons.push(if n == 8 && slow_int8 {
                    "Slow INT8 N=8: Optimal W2/T4 (matched +35% к 1P/T4); \
                     4P matched нет; Productive=Optimal"
                        .to_string()
                } else if n == 8 {
                    "Slow FP32/Custom N=8: 2P/T4 throughput +9.5% <10% при худших \
                     TTFC/RAM; Optimal W1/T4; Productive=Optimal"
                        .to_string()
                } else {
                    "медленная/неизвестная модель: W ≤ 2, T=4 — консервативная \
                     экстраполяция; Productive=Optimal"
                        .to_string()
                });
                (slow_w, t_opt)
            }
            ParallelProfile::Productive if n == 8 && fast_fp32 => {
                reasons.push(
                    "Fast FP32 N=8: 3P/4P не допускались, ≥10% нет; \
                     Productive=Optimal"
                        .to_string(),
                );
                (w_opt, t_opt)
            }
            ParallelProfile::Productive => {
                let w = w_prod;
                let t = (n / w).clamp(1, t_cap);
                if fast_int8 && n == 8 {
                    reasons.push(
                        "Fast INT8 N=8: 4P/T2 throughput +14% к 2P/T3 \
                         (RTF −12.3%), 3/3 блока"
                            .to_string(),
                    );
                }
                if w == w_opt && t == t_opt {
                    reasons.push("W_prod=W_opt: цель совпадает с Optimal".to_string());
                }
                (w, t)
            }
            ParallelProfile::Custom => unreachable!("Custom обработан выше"),
        };

        let cpu_w = target_w.min(caps.max_workers_per_process(1)).max(1);
        if cpu_w < target_w {
            reasons.push(format!("CPU: W ≤ {cpu_w} при N={n}, P=1"));
        }
        let per = crate::hwlimits::ram_per_pocket_mb(precision);
        let available_mb = caps
            .available_ram_mb
            .unwrap_or_else(|| caps.conservative_available_mb());
        let fit = available_mb.saturating_sub(crate::hwlimits::RAM_RESERVE_MB) / per;
        let effective_w = cpu_w.min(fit.min(u32::MAX as u64) as u32);
        let available = effective_w >= 1;
        if fit < cpu_w as u64 {
            if fit == 0 {
                reasons.push(format!(
                    "RAM: даже 1 Pocket не помещается (нужно ≈{} МиБ с резервом, \
                     оценка доступной {} МиБ)",
                    per + crate::hwlimits::RAM_RESERVE_MB,
                    available_mb
                ));
            } else {
                reasons.push(format!(
                    "RAM: цель {target_w} Pocket, эффективно {effective_w} \
                     (нужно ≈{} МиБ с резервом, оценка доступной {} МиБ)",
                    target_w as u64 * per + crate::hwlimits::RAM_RESERVE_MB,
                    available_mb
                ));
            }
        }
        let effective_w_raw = effective_w;
        let mut available = available;
        let (settings_w, settings_t) =
            if profile == ParallelProfile::Productive && effective_w_raw < target_w {
                // D2: промежуточный W/T для Productive не подтверждён matched-
                // серией. Если целевой Productive не помещается, эффективной
                // конфигурацией становится Optimal (с его T), а Productive
                // остаётся намерением и target — в диагностике.
                let opt = Self::select_preset(ParallelProfile::Optimal, model, caps)
                    .expect("Optimal-профиль всегда существует");
                let opt_w = opt.settings.workers_per_process;
                let opt_t = opt.settings.ort_threads;
                reasons.push(if available {
                    format!(
                        "Productive W{target_w}/T{target_t} не помещается целиком \
                     (effective W{effective_w_raw}); выбран effective Optimal \
                     W{opt_w}/T{opt_t} — промежуточный вариант не подтверждён"
                    )
                } else {
                    format!(
                        "Productive W{target_w} не помещается; fallback Optimal \
                     W{opt_w}/T{opt_t}, профиль недоступен"
                    )
                });
                available = opt.available;
                (opt_w, opt_t)
            } else {
                (if available { effective_w_raw } else { 1 }, target_t)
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
            available,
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

/// G6.10: результат выбора автоматического профиля. `target` — цель по
/// CPU-бюджету, `settings` — эффективная конфигурация после RAM-лимита;
/// `available=false` означает, что даже 1 Pocket не помещается по оценке
/// RAM (профиль нельзя объявлять доступным).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresetSelection {
    pub settings: ParallelSettings,
    pub target: ParallelSettings,
    pub reasons: Vec<String>,
    pub available: bool,
}

impl PresetSelection {
    /// Компактная диагностика target/effective и причин уменьшения.
    pub fn diagnostics_line(&self) -> String {
        let t = &self.target;
        let e = &self.settings;
        let tuple = |s: &ParallelSettings| {
            format!(
                "P{} W{} C{} T{}",
                s.processes, s.workers_per_process, s.max_concurrent_chunks, s.ort_threads
            )
        };
        if !self.available {
            return format!(
                "профиль недоступен: цель {} · эффективно {} · {}",
                tuple(t),
                tuple(e),
                self.reasons.join("; ")
            );
        }
        let base = if t == e {
            format!("цель=эффективно: {}", tuple(t))
        } else {
            format!("цель: {} · эффективно: {}", tuple(t), tuple(e))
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
    /// настроек с более мощного компьютера; временное снижение доступной
    /// RAM значения НЕ уменьшает — RAM проверяется отдельным механизмом).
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
    /// ЭФФЕКТИВНУЮ конфигурацию (как нажатие кнопки профиля), включая
    /// Productive-fallback на effective Optimal при нехватке RAM/CPU.
    /// `Custom` и неизменная модель не трогаются; RAM между кадрами/во
    /// время job автоматически не пересчитывается. Возвращает true, если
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

    /// G6.10: единая функция пресетов — цель/эффективно, model/precision,
    /// RAM boundary/unknown, экстраполяция N и legacy-профиль.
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
        assert!(opt.available && opt.reasons.is_empty());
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
        // G6.10: на измеренном N=8 Productive=Optimal (нет ≥10% у 4 Pocket)
        let prod = ParallelSettings::select_preset(ParallelProfile::Productive, fast, &caps8)
            .expect("авто-профиль");
        assert_eq!(
            (
                prod.settings.processes,
                prod.settings.workers_per_process,
                prod.settings.max_concurrent_chunks,
                prod.settings.ort_threads
            ),
            (1, 2, 2, 2),
            "Fast FP32 Productive=Optimal по tuple (profile отличается)"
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
            (4, 4, 2),
            "Fast INT8 Productive: 4P/T2 (throughput +14% к 2P/T3)"
        );
        assert!(prod_i8.reasons.iter().any(|r| r.contains("12.3")));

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

        // RAM boundary: FP32 3 ГБ → target W2, effective W1;
        // INT8 3 ГБ → (3072−1500)/700 = 2, т.е. цель помещается.
        let tight = crate::hwlimits::HardwareCapabilities::new(8, sixteen, Some(3 * 1024));
        let opt_fp32 =
            ParallelSettings::select_preset(ParallelProfile::Optimal, fast, &tight).unwrap();
        assert_eq!(opt_fp32.target.workers_per_process, 2);
        assert_eq!(opt_fp32.settings.workers_per_process, 1);
        assert!(opt_fp32.available);
        assert!(opt_fp32.reasons.iter().any(|r| r.contains("RAM")));
        let opt_int8 = ParallelSettings::select_preset(
            ParallelProfile::Optimal,
            ModelChoice::FastInt8,
            &tight,
        )
        .unwrap();
        assert_eq!(opt_int8.settings.workers_per_process, 2);
        assert!(opt_int8.reasons.is_empty());

        // Даже 1 Pocket не помещается: профиль НЕ доступен, но tuple остаётся
        // валидным для диагностики/ручного решения.
        let no_ram = crate::hwlimits::HardwareCapabilities::new(8, sixteen, Some(2000));
        let impossible =
            ParallelSettings::select_preset(ParallelProfile::Optimal, fast, &no_ram).unwrap();
        assert!(!impossible.available);
        assert_eq!(impossible.settings.workers_per_process, 1);
        assert!(impossible.diagnostics_line().contains("недоступен"));

        // Неизвестная RAM: консервативный fallback, а не «безгранично».
        let unknown = crate::hwlimits::HardwareCapabilities::new(8, sixteen, None);
        let u = ParallelSettings::select_preset(ParallelProfile::Optimal, fast, &unknown).unwrap();
        assert_eq!(u.settings.workers_per_process, 2);
        assert!(u.available);

        // Slow/Custom N=8: FP32/Custom — измеренный W1/T4, Slow INT8 —
        // W2/T4 (+35% против 1P); Productive=Optimal.
        for (slow, w) in [
            (ModelChoice::Slow, 1),
            (ModelChoice::SlowInt8, 2),
            (ModelChoice::Custom, 1),
        ] {
            let o =
                ParallelSettings::select_preset(ParallelProfile::Optimal, slow, &caps8).unwrap();
            assert_eq!(
                (o.target.workers_per_process, o.target.ort_threads),
                (w, 4),
                "{slow:?}"
            );
            let p =
                ParallelSettings::select_preset(ParallelProfile::Productive, slow, &caps8).unwrap();
            assert_eq!(
                (
                    p.settings.processes,
                    p.settings.workers_per_process,
                    p.settings.max_concurrent_chunks,
                    p.settings.ort_threads
                ),
                (
                    o.settings.processes,
                    o.settings.workers_per_process,
                    o.settings.max_concurrent_chunks,
                    o.settings.ort_threads
                ),
                "{slow:?}: Productive=Optimal по tuple"
            );
            assert!(p.reasons.iter().any(|r| r.contains("Productive=Optimal")));
        }

        // Экстраполяция для неизмеренных N: N=10 W_opt2/T4 vs W_prod4/T2;
        // N=15 — 3/T4 vs 4/T3; N>=16 цели совпадают по CPU-бюджету.
        for (n, ow, ot, pw, pt) in [
            (10, 2, 4, 4, 2),
            (15, 3, 4, 4, 3),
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
        let o32 = ParallelSettings::select_preset(ParallelProfile::Optimal, fast, &caps32).unwrap();
        assert_eq!(
            (
                p32.target.processes,
                p32.target.workers_per_process,
                p32.target.max_concurrent_chunks,
                p32.target.ort_threads
            ),
            (
                o32.target.processes,
                o32.target.workers_per_process,
                o32.target.max_concurrent_chunks,
                o32.target.ort_threads
            ),
            "Productive=Optimal по tuple (profile отличается)"
        );
        assert!(p32.reasons.iter().any(|r| r.contains("совпадает")));

        // Fast INT8 Productive: T ≤ 3 на больших N (экстраполяция).
        for (n, t) in [(15, 3), (18, 3), (32, 3), (64, 3)] {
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

    /// G6.10/D1: FirstRun применяет актуальный Optimal один раз; низкая
    /// RAM даёт effective W1, полностью недоступная — available=false.
    #[test]
    fn g610_first_run_profile_and_ram_boundaries() {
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
            (
                s.parallel_cpu.processes,
                s.parallel_cpu.workers_per_process,
                s.parallel_cpu.max_concurrent_chunks,
                s.parallel_cpu.ort_threads
            ),
            (1, 2, 2, 2),
            "новый Fast FP32 Optimal"
        );
        assert!(sel.available);
        assert_eq!(sel.target, sel.settings);
        // Slow-модели при first-run используют свои правила.
        let mut slow = GuiSettings {
            model: ModelChoice::Slow,
            ..Default::default()
        };
        let sel_slow = slow.initialize_first_run_profile(&caps).unwrap();
        assert_eq!(
            (
                sel_slow.settings.workers_per_process,
                sel_slow.settings.ort_threads
            ),
            (1, 4)
        );
        let mut slow_i8 = GuiSettings {
            model: ModelChoice::SlowInt8,
            ..Default::default()
        };
        let sel_i8 = slow_i8.initialize_first_run_profile(&caps).unwrap();
        assert_eq!(
            (
                sel_i8.settings.workers_per_process,
                sel_i8.settings.ort_threads
            ),
            (2, 4)
        );
        // Низкая RAM: W урезан, но 1 Pocket помещается.
        let low = crate::hwlimits::HardwareCapabilities::new(8, Some(16 * 1024), Some(3 * 1024));
        let mut s_low = GuiSettings {
            model: ModelChoice::Fast,
            ..Default::default()
        };
        let sel_low = s_low.initialize_first_run_profile(&low).unwrap();
        assert!(sel_low.available);
        assert_eq!(sel_low.target.workers_per_process, 2);
        assert_eq!(sel_low.settings.workers_per_process, 1);
        assert!(sel_low.diagnostics_line().contains("RAM"));
        // Даже 1 Pocket не помещается — не заявлять профиль доступным.
        let no = crate::hwlimits::HardwareCapabilities::new(8, Some(16 * 1024), Some(2000));
        let mut s_no = GuiSettings::default();
        let sel_no = s_no.initialize_first_run_profile(&no).unwrap();
        assert!(!sel_no.available);
        assert!(sel_no.diagnostics_line().contains("недоступен"));
    }

    /// G6.10/D2: при RAM/CPU-урезании Productive эффективной становится
    /// конфигурация Optimal (её W/T); target Productive сохраняется.
    #[test]
    fn g610_productive_ram_fallback() {
        let target =
            crate::hwlimits::HardwareCapabilities::new(8, Some(16 * 1024), Some(16 * 1024));
        let p = ParallelSettings::select_preset(
            ParallelProfile::Productive,
            ModelChoice::FastInt8,
            &target,
        )
        .unwrap();
        assert_eq!(
            (p.target.workers_per_process, p.target.ort_threads),
            (4, 2),
            "целевой Productive"
        );
        assert_eq!(
            (p.settings.workers_per_process, p.settings.ort_threads),
            (4, 2)
        );
        assert_eq!(p.settings.profile, ParallelProfile::Productive);

        // fit = 1/2/3/4: до 4 Pocket эффективная конфигурация — Optimal.
        for (avail, w, t) in [(2200, 1, 3), (2900, 2, 3), (3600, 2, 3), (4300, 4, 2)] {
            let caps = crate::hwlimits::HardwareCapabilities::new(8, Some(16 * 1024), Some(avail));
            let p = ParallelSettings::select_preset(
                ParallelProfile::Productive,
                ModelChoice::FastInt8,
                &caps,
            )
            .unwrap();
            assert_eq!(
                (p.settings.workers_per_process, p.settings.ort_threads),
                (w, t),
                "fit для available={avail}"
            );
            assert_eq!((p.target.workers_per_process, p.target.ort_threads), (4, 2));
            assert_eq!(p.settings.profile, ParallelProfile::Productive);
            assert!(p.diagnostics_line().contains("эффективно"));
            if w < 4 {
                assert!(
                    p.reasons.iter().any(|r| r.contains("effective Optimal")),
                    "причина fallback: {:?}",
                    p.reasons
                );
            }
        }
        // fit=0 — недоступно, но fallback Optimal также помечен unavailable.
        let zero = crate::hwlimits::HardwareCapabilities::new(8, Some(16 * 1024), Some(1500));
        let p_zero = ParallelSettings::select_preset(
            ParallelProfile::Productive,
            ModelChoice::FastInt8,
            &zero,
        )
        .unwrap();
        assert!(!p_zero.available);
        assert_eq!(
            (
                p_zero.settings.workers_per_process,
                p_zero.settings.ort_threads
            ),
            (1, 3)
        );
        assert_eq!(
            (p_zero.target.workers_per_process, p_zero.target.ort_threads),
            (4, 2)
        );

        // Другие N: урезанный Productive не оставляет худший T.
        for n in [10, 15, 18, 32, 64] {
            let caps = crate::hwlimits::HardwareCapabilities::new(n, Some(16 * 1024), Some(3000));
            let p = ParallelSettings::select_preset(
                ParallelProfile::Productive,
                ModelChoice::FastInt8,
                &caps,
            )
            .unwrap();
            let o = ParallelSettings::select_preset(
                ParallelProfile::Optimal,
                ModelChoice::FastInt8,
                &caps,
            )
            .unwrap();
            assert_eq!(
                (p.settings.workers_per_process, p.settings.ort_threads),
                (o.settings.workers_per_process, o.settings.ort_threads),
                "N={n}: fallback на effective Optimal"
            );
            assert_eq!(p.settings.profile, ParallelProfile::Productive);
        }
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
            (1, 2, 2, 4),
            "Slow Productive: W ≤ 2, T=4"
        );
        assert_eq!(s.parallel_cpu.profile, ParallelProfile::Productive);
        assert!(!s.apply_model_change_profile(ModelChoice::Slow, &caps));
        // Custom не пересчитывается.
        s.model = ModelChoice::Fast;
        s.parallel_cpu.profile = ParallelProfile::Custom;
        assert!(!s.apply_model_change_profile(ModelChoice::Slow, &caps));
        assert_eq!(s.parallel_cpu.workers_per_process, 2);
    }

    /// G6.10/D2: смена модели при низкой RAM применяет effective fallback
    /// (Optimal), а не недостижимый target Productive.
    #[test]
    fn g610_model_change_uses_effective_fallback() {
        let caps = crate::hwlimits::HardwareCapabilities::new(8, Some(16 * 1024), Some(3 * 1024));
        let mut s = GuiSettings {
            model: ModelChoice::FastInt8,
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
                s.parallel_cpu.workers_per_process,
                s.parallel_cpu.max_concurrent_chunks,
                s.parallel_cpu.ort_threads
            ),
            (2, 2, 3),
            "Fast INT8 Productive target W4/T2 не помещается → Optimal W2/T3"
        );
        assert_eq!(s.parallel_cpu.profile, ParallelProfile::Productive);
        // Переключение на Slow при той же RAM: Slow Productive = W1/T4.
        s.model = ModelChoice::Slow;
        assert!(s.apply_model_change_profile(ModelChoice::FastInt8, &caps));
        assert_eq!(
            (
                s.parallel_cpu.workers_per_process,
                s.parallel_cpu.ort_threads
            ),
            (1, 4)
        );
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
