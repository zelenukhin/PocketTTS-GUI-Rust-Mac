//! G6.8: динамические аппаратные ограничения параллелизма P/W/C/T.
//!
//! Единая модель для GUI, валидации настроек и production-конвейера:
//! жёсткие диапазоны определяются реальными характеристиками компьютера
//! (логические ядра CPU), а не фиксированными константами. Оценка доступной
//! RAM снимается системными API в момент отображения/запуска и проверяется
//! повторно непосредственно перед стартом задания.
//!
//! Разделение слоёв (ТЗ §6):
//! 1. `HardwareCapabilities::detect()` — характеристики реального железа;
//! 2. чистая вычислительная логика (`clamp_to_hardware`,
//!    `is_within_cpu_limits`, `combo_ranges`, `ram_admission`) —
//!    детерминированно тестируется на подставных характеристиках;
//! 3. валидация конфигурации (`validate`) + формирование предупреждений;
//! 4. проверка памяти перед запуском — `ram_admission` на свежих
//!    характеристиках (GUI и конвейер вызывают одну и ту же функцию,
//!    молчаливых расхождений «GUI разрешил — конвейер подменил» нет).
//!
//! Правила (ТЗ §4):
//! - `1 ≤ P ≤ N` (N — логические ядра CPU);
//! - `1 ≤ W ≤ floor(N / P)`, суммарно `P × W ≤ N`;
//! - `1 ≤ C ≤ P × W` (при изменении P/W диапазон C пересчитывается);
//! - `1 ≤ T ≤ 16` — ORT-потоки НЕ связаны с числом процессов/воркеров;
//! - `C × T ≤ N` — рекомендация: превышение даёт неблокирующее
//!   предупреждение, но не запрещает конфигурацию и не уменьшает T.
//!
//! Оценки RAM (ТЗ §5) централизованы здесь и используются везде:
//! один Pocket ≈ 1100 МиБ FP32 / 700 МиБ INT8 (замеры
//! docs/CPU_BATCH_WORKERS_RESEARCH.md и out/parallel_bench: P1W1 RSS
//! 1091 МБ на M1; P2W2 — 3717 МБ ≤ 4×1100, т.е. оценка покрывает и
//! накладные расходы процессов/IPC с запасом, отдельный член не нужен),
//! резерв 1500 МиБ для GUI/ОС/кодирования звука.

use crate::settings::ParallelSettings;
use shtorm_engine::ModelPrecision;

/// Верхняя граница intra-op потоков ORT на одну сессию (существующий
/// диапазон T, не связан с числом ядер и конфигурацией P/W/C).
pub const ORT_THREADS_MAX: u32 = 16;

/// Оценка RAM одного Pocket (5 ONNX-сессий), МиБ — замеры
/// docs/CPU_BATCH_WORKERS_RESEARCH.md (§4/§11) и M1-бенчмарка
/// out/parallel_bench (P1W1 RSS 1091 МБ FP32).
pub const RAM_PER_POCKET_FP32_MB: u64 = 1100;
/// То же для INT8-графов (main/flow/decoder квантованные).
pub const RAM_PER_POCKET_INT8_MB: u64 = 700;
/// Минимальный резерв RAM для GUI, ОС и сопутствующих операций
/// (ffmpeg-энкодер, буферы), МиБ. Значение существующего механизма
/// (ram_limit_workers, G6.6) — сохранено без изменений.
pub const RAM_RESERVE_MB: u64 = 1500;
/// Документированный консервативный fallback, когда установить объём
/// памяти не удалось вовсе: считаем доступными 4 ГиБ (хватает на 1–2
/// Pocket). Отсутствие информации НЕ трактуется как неограниченная память.
pub const RAM_ASSUMED_AVAILABLE_MB: u64 = 4096;

/// RAM одного Pocket по точности графов, МиБ (единый источник для GUI,
/// настроек и конвейера).
pub fn ram_per_pocket_mb(precision: ModelPrecision) -> u64 {
    match precision {
        ModelPrecision::Fp32 => RAM_PER_POCKET_FP32_MB,
        ModelPrecision::Int8 => RAM_PER_POCKET_INT8_MB,
    }
}

// ============================================================================
// 1. Характеристики реального оборудования
// ============================================================================

/// Аппаратные характеристики, снятые в момент вызова (доступная RAM
/// подвижна — переопрос системных API перед каждым использованием).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HardwareCapabilities {
    /// N — число логических ядер CPU, доступных процессу
    /// (`std::thread::available_parallelism` — учитывает ограничения ОС;
    /// таблиц процессоров нет, новые поколения Apple Silicon
    /// поддерживаются автоматически).
    pub logical_cpus: u32,
    /// Полный объём физической памяти, МиБ (None — определить не удалось).
    pub total_ram_mb: Option<u64>,
    /// Оценка доступной памяти, МиБ (None — определить не удалось;
    /// вызовы должны применять `conservative_available_mb`).
    pub available_ram_mb: Option<u64>,
}

impl HardwareCapabilities {
    /// Снять характеристики реальной машины.
    ///
    /// Диагностическое переопределение: `SHTORM_GUI_RAM_ASSUME_MB=<МиБ>`
    /// заменяет оценку доступной RAM системного API заданным значением
    /// (воспроизводимая проверка допуска/отказа без реальной загрузки
    /// Pocket и ручная диагностика; на логические ядра CPU не влияет).
    pub fn detect() -> Self {
        if let Some(assumed) = assumed_available_ram_mb() {
            let mut caps = Self {
                logical_cpus: logical_cpus(),
                total_ram_mb: total_ram_mb(),
                available_ram_mb: Some(assumed),
            };
            // согласованность полей: «доступная» не больше «установленной»
            if caps.total_ram_mb.is_none_or(|t| t < assumed) {
                caps.total_ram_mb = Some(assumed);
            }
            return caps;
        }
        // Юнит-тесты крейта: характеристики по умолчанию фиксированы —
        // поведение production-путей (клампы, RAM-допуск) не зависит от
        // машины и её текущей загрузки, запускающие тесты. Реальные
        // системные измерения проверяются отдельным тестом платформенных
        // функций (total_ram_mb/available_ram_mb); сценарии отказа
        // задаются через SHTORM_GUI_RAM_ASSUME_MB (ветка выше), а реальные
        // прогоны на физическом железе — через SHTORM_GUI_RAM_MEASURE=1
        // (настоящий опрос системных API даже под cargo test).
        #[cfg(test)]
        {
            if std::env::var("SHTORM_GUI_RAM_MEASURE").as_deref() != Ok("1") {
                return Self {
                    logical_cpus: TEST_DEFAULT_LOGICAL_CPUS,
                    total_ram_mb: Some(TEST_DEFAULT_RAM_MB),
                    available_ram_mb: Some(TEST_DEFAULT_RAM_MB),
                };
            }
        }
        Self {
            logical_cpus: logical_cpus(),
            total_ram_mb: total_ram_mb(),
            available_ram_mb: available_ram_mb(),
        }
    }

    /// Подставные характеристики для тестов логики (ТЗ §11.1: без
    /// физического доступа к каждому процессору Apple Silicon).
    pub fn new(
        logical_cpus: u32,
        total_ram_mb: Option<u64>,
        available_ram_mb: Option<u64>,
    ) -> Self {
        Self {
            logical_cpus,
            total_ram_mb,
            available_ram_mb,
        }
    }

    /// Жёсткий потолок процессов: P ≤ N (минимум 1, если ядро одно).
    pub fn max_processes(&self) -> u32 {
        self.logical_cpus.max(1)
    }

    /// Жёсткий потолок воркеров при данном P: W ≤ floor(N / P)
    /// (инвариант P × W ≤ N); минимум 1.
    pub fn max_workers_per_process(&self, processes: u32) -> u32 {
        let p = processes.max(1);
        (self.max_processes() / p).max(1)
    }

    /// Консервативная оценка доступной RAM, когда системный API не дал
    /// ответа: половина установленного объёма, а при полном отсутствии
    /// информации — документированная константа. Отсутствие оценки никогда
    /// не трактуется как неограниченная память.
    pub fn conservative_available_mb(&self) -> u64 {
        self.total_ram_mb
            .map(|t| t / 2)
            .unwrap_or(RAM_ASSUMED_AVAILABLE_MB)
    }
}

/// N — логические ядра CPU. `available_parallelism` — решение ОС для
/// текущего процесса (учитывает affinity); при недоступности —
/// консервативное 1 ядро (параллелизм отключается, а не размыкается).
fn logical_cpus() -> u32 {
    std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(1)
}

/// Диагностическое переопределение оценки доступной RAM (МиБ) через
/// `SHTORM_GUI_RAM_ASSUME_MB`: некорректное/неположительное значение
/// игнорируется (ошибок не добавляет).
fn assumed_available_ram_mb() -> Option<u64> {
    parse_assumed_ram_mb(&std::env::var("SHTORM_GUI_RAM_ASSUME_MB").ok()?)
}

/// Чистый разбор значения переопределения (пробелы вокруг допустимы;
/// ноль и мусор игнорируются).
fn parse_assumed_ram_mb(raw: &str) -> Option<u64> {
    raw.trim().parse::<u64>().ok().filter(|v| *v > 0)
}

/// Детерминированные характеристики юнит-тестов крейта (cfg(test)):
/// N=8 и 16 ГиБ RAM — типовая машина разработки; тесты, которым нужны
/// другие значения, задают их явно (`HardwareCapabilities::new`) или
/// через SHTORM_GUI_RAM_ASSUME_MB.
#[cfg(test)]
const TEST_DEFAULT_LOGICAL_CPUS: u32 = 8;
#[cfg(test)]
const TEST_DEFAULT_RAM_MB: u64 = 16 * 1024;

// ============================================================================
// 2. Системные API памяти
// ============================================================================

/// Полный объём физической памяти, МиБ.
#[cfg(target_os = "macos")]
fn total_ram_mb() -> Option<u64> {
    // sysctl hw.memsize — байты; нативный API, без внешних команд.
    let name = b"hw.memsize\0";
    let mut value: libc::c_ulonglong = 0;
    let mut size = std::mem::size_of::<libc::c_ulonglong>() as libc::size_t;
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr().cast(),
            &mut value as *mut _ as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0).then_some(value / (1024 * 1024))
}

// Освобождение mach send-right (в libc отсутствует; объявляется здесь,
// чтобы не вводить зависимость mach2 ради одной функции).
#[cfg(target_os = "macos")]
extern "C" {
    fn mach_port_deallocate(
        task: libc::mach_port_t,
        name: libc::mach_port_t,
    ) -> libc::kern_return_t;
}

/// Оценка доступной RAM на macOS, МиБ.
///
/// `host_statistics64(HOST_VM_INFO64)` — нативный mach-API. Оценка
/// доступной памяти = страницы `free + inactive + purgeable`:
/// - свободные страницы alone — заниженная оценка на macOS (система
///   держит память под файловый кэш);
/// - speculative-страницы УЖЕ входят в free_count (комментарий SDK
///   mach/vm_statistics.h) и повторно не складываются;
/// - inactive/purgeable — reclaimable-страницы: ядро отдаёт их под
///   давление без необходимости сброса на диск (unified memory и
///   компрессия учтены именно так; сжатые страницы компрессора чужих
///   процессов доступными не считаются);
/// - полный объём установленной RAM НЕ считается доступным.
///
/// Оценка приближённая (не гарантия отсутствия OOM): давление памяти и
/// потребление соседних процессов меняют картину между снятием выборки
/// и загрузкой Pocket — поэтому перед запуском выполняется повторная
/// проверка, а резерв RAM_RESERVE_MB покрывает остаточную погрешность.
#[cfg(target_os = "macos")]
fn available_ram_mb() -> Option<u64> {
    // mach_host_self() в libc помечен deprecated с советом перейти на
    // mach2 — отдельную зависимость не вводим, подавляем только линт.
    #[allow(deprecated)]
    let host = unsafe { libc::mach_host_self() };
    #[allow(deprecated)]
    let task = unsafe { libc::mach_task_self() };
    let mut stats: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    // count >= потребного ядру: ядро отвечает собственным количеством
    // элементов (эмпирически проверено: count=256 и count=38 обе
    // возвращают SUCCESS с out=38 на macOS 13), структура libc — самая
    // свежая из известных SDK, переполнения буфера нет.
    let mut count = libc::HOST_VM_INFO64_COUNT;
    let rc = unsafe {
        libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            &mut stats as *mut _ as libc::host_info64_t,
            &mut count,
        )
    };
    // send-right хоста возвращается в любом исходе: GUI опрашивает RAM
    // каждый кадр — без deallocate refcount порта рос бы безгранично.
    unsafe {
        mach_port_deallocate(task, host);
    }
    if rc != libc::KERN_SUCCESS {
        return None;
    }
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page <= 0 {
        return None;
    }
    let pages =
        stats.free_count as u64 + stats.inactive_count as u64 + stats.purgeable_count as u64;
    let bytes = pages.saturating_mul(page as u64);
    Some(bytes / (1024 * 1024))
}

/// Полный объём физической памяти, МиБ (Windows — GlobalMemoryStatusEx).
#[cfg(windows)]
fn total_ram_mb() -> Option<u64> {
    let st = global_memory_status()?;
    Some(st.ullTotalPhys / (1024 * 1024))
}

/// Оценка доступной RAM, МиБ (Windows — ullAvailPhys; прежний механизм
/// G6.6 сохранён).
#[cfg(windows)]
fn available_ram_mb() -> Option<u64> {
    let st = global_memory_status()?;
    Some(st.ullAvailPhys / (1024 * 1024))
}

#[cfg(windows)]
fn global_memory_status() -> Option<windows_sys::Win32::System::SystemInformation::MEMORYSTATUSEX> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut st: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    st.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    (unsafe { GlobalMemoryStatusEx(&mut st) } != 0).then_some(st)
}

/// Нераспознанная платформа: объём неизвестен → вызывающий код применяет
/// документированный консервативный fallback (не «бесконечная память»).
#[cfg(not(any(target_os = "macos", windows)))]
fn total_ram_mb() -> Option<u64> {
    None
}

#[cfg(not(any(target_os = "macos", windows)))]
fn available_ram_mb() -> Option<u64> {
    None
}

// ============================================================================
// 3. Чистая логика ограничений P/W/C/T (тестируется на подставных данных)
// ============================================================================

/// Зажать конфигурацию в жёсткие аппаратные диапазоны:
/// P → 1..=N, W → 1..=floor(N/P), C → 1..=P×W, T → 1..=16.
/// Приоритет — только что изменённому параметру: зависимые поля
/// уменьшаются предсказуемо, независимые не трогаются. Арифметика
/// насыщения — повреждённые конфиги (значения у границ u32) не
/// переполняются. Возвращает true, если конфигурация изменилась
/// (диагностика переноса настроек с более мощной машины).
pub fn clamp_to_hardware(cfg: &mut ParallelSettings, caps: &HardwareCapabilities) -> bool {
    let before = *cfg;
    let pmax = caps.max_processes();
    cfg.processes = cfg.processes.clamp(1, pmax);
    let wmax = caps.max_workers_per_process(cfg.processes);
    cfg.workers_per_process = cfg.workers_per_process.clamp(1, wmax);
    cfg.ort_threads = cfg.ort_threads.clamp(1, ORT_THREADS_MAX);
    let pockets = cfg.total_pockets();
    cfg.max_concurrent_chunks = cfg.max_concurrent_chunks.clamp(1, pockets);
    *cfg != before
}

/// Проверка жёстких инвариантов конфигурации БЕЗ правки (ТЗ §11.2):
/// P ≥ 1 ≤ N; W ≥ 1 ≤ floor(N/P); C ≥ 1 ≤ P×W; 1 ≤ T ≤ 16.
pub fn is_within_cpu_limits(cfg: &ParallelSettings, caps: &HardwareCapabilities) -> bool {
    let n = caps.max_processes();
    cfg.processes >= 1
        && cfg.processes <= n
        && cfg.workers_per_process >= 1
        && cfg.workers_per_process <= caps.max_workers_per_process(cfg.processes)
        && cfg.max_concurrent_chunks >= 1
        && cfg.max_concurrent_chunks <= cfg.total_pockets()
        && cfg.ort_threads >= 1
        && cfg.ort_threads <= ORT_THREADS_MAX
}

/// Диапазоны значений ComboBox GUI для ТЕКУЩЕЙ конфигурации: предел P
/// не зависит от полей, предел W зависит от выбранного P, предел C — от
/// P×W (после зажима; GUI показывает уже допустимые значения).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParallelComboRanges {
    pub max_processes: u32,
    pub max_workers: u32,
    pub max_chunks: u32,
}

pub fn combo_ranges(cfg: &ParallelSettings, caps: &HardwareCapabilities) -> ParallelComboRanges {
    let pmax = caps.max_processes();
    let p = cfg.processes.clamp(1, pmax);
    let wmax = caps.max_workers_per_process(p);
    let w = cfg.workers_per_process.clamp(1, wmax);
    ParallelComboRanges {
        max_processes: pmax,
        max_workers: wmax,
        max_chunks: p.saturating_mul(w),
    }
}

// ============================================================================
// 4. Оценка и допуск RAM
// ============================================================================

/// Требуемая RAM конфигурации БЕЗ резерва, МиБ: столько займут Pocket,
/// которые реально будут загружены (P=1 → min(W, C); P>1 → все P×W —
/// существующая семантика загрузки), по оценке на один Pocket выбранной
/// точности. Накладные расходы процессов/IPC отдельным членом не нужны:
/// оценка на Pocket (1100/700) измерена на P1W1 (весь процесс целиком) и
/// консервативна при W>1 и P>1 (M1: P2W2 RSS 3717 МБ ≤ 4×1100).
pub fn estimate_ram_required_mb(cfg: &ParallelSettings, precision: ModelPrecision) -> u64 {
    let pockets = cfg.planned_pockets() as u64;
    pockets.saturating_mul(ram_per_pocket_mb(precision))
}

/// Итог проверки RAM конфигурации (ТЗ §5.4–5.5). Жёсткое условие допуска:
/// `required ≤ available`, где required включает минимальный резерв
/// (GUI/ОС/звукокодирование), а available — системная оценка доступной
/// памяти (или явно документированный консервативный fallback, если
/// системный API не ответил: отсутствие информации ≠ неограниченная
/// память). Оценка — не гарантия отсутствия OOM: давление памяти меняется
/// во время работы, поэтому перед запуском выполняется повторная проверка.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RamAdmission {
    /// Проходит ли конфигурация по RAM (жёсткое условие запуска).
    pub fits: bool,
    /// Требуемая RAM вместе с резервом, МиБ.
    pub required_mb: u64,
    /// Оценка доступной RAM, МиБ (системная или консервативная).
    pub available_mb: u64,
    /// true — доступная RAM получена системным API; false — консервативный
    /// fallback (в GUI отображается пояснением, запуску не мешает).
    pub measured: bool,
}

/// Проверка допуска конфигурации по RAM на заданных характеристиках.
pub fn ram_admission(
    cfg: &ParallelSettings,
    caps: &HardwareCapabilities,
    precision: ModelPrecision,
) -> RamAdmission {
    let required = estimate_ram_required_mb(cfg, precision).saturating_add(RAM_RESERVE_MB);
    let (available, measured) = match caps.available_ram_mb {
        Some(v) => (v, true),
        None => (caps.conservative_available_mb(), false),
    };
    RamAdmission {
        fits: available >= required,
        required_mb: required,
        available_mb: available,
        measured,
    }
}

impl RamAdmission {
    /// Строка для информационной строки GUI (краткая оценка).
    pub fn short_line(&self) -> String {
        let avail = format_gb(self.available_mb);
        if self.measured {
            format!(
                "RAM ≈ {avail} доступно · требуется ≈ {}",
                format_gb(self.required_mb)
            )
        } else {
            format!(
                "RAM ≈ {avail} (консервативная оценка, системный API не ответил) · требуется ≈ {}",
                format_gb(self.required_mb)
            )
        }
    }

    /// Полное сообщение при отказе запуска (ТЗ §5.5: сообщить требуемый и
    /// оценочный доступный объём, предложить уменьшить число Pocket).
    pub fn refusal_message(&self, cfg: &ParallelSettings, precision: ModelPrecision) -> String {
        let per = ram_per_pocket_mb(precision);
        let loaded = cfg.planned_pockets();
        format!(
            "Недостаточно оперативной памяти для этой конфигурации: требуется \
             ≈ {} ({} загружаемых Pocket × {} МиБ + резерв {} МиБ), доступно ≈ {}. \
             Уменьшите количество экземпляров Pocket (сейчас P×W = {}, загружаться \
             будет {}) или выберите модель INT8 (≈ {} МиБ на Pocket). \
             Настройки сохранены без изменений",
            format_gb(self.required_mb),
            loaded,
            per,
            RAM_RESERVE_MB,
            format_gb(self.available_mb),
            cfg.total_pockets(),
            loaded,
            RAM_PER_POCKET_INT8_MB,
        )
    }
}

/// Форматирование МиБ в ГБ с одним знаком (в стиле существующей строки
/// «~{:.1} ГБ RAM» из GUI).
pub fn format_gb(mb: u64) -> String {
    format!("{:.1} ГБ", mb as f64 / 1024.0)
}

// ============================================================================
// 5. Сводная валидация (GUI + запуск)
// ============================================================================

/// Сводная проверка конфигурации: жёсткие CPU-инварианты, вычислительный
/// бюджет и допуск RAM. Одна и та же структура используется блоком GUI и
/// запуском одиночного/пакетного синтеза.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParallelValidation {
    /// Конфигурация проходит жёсткие CPU-инварианты (P/W/C/T против N).
    pub cpu_ok: bool,
    /// Вычислительный бюджет C × T (НЕ число системных потоков: один Pocket
    /// держит 5 ONNX-сессий, каждая со своим пулом ORT-потоков).
    pub cpu_budget: u64,
    /// C × T > N — предупреждение о возможной конкуренции за ядра;
    /// неблокирующее, T не уменьшается, запуск не запрещается.
    pub budget_exceeds_cores: bool,
    /// Pocket, которые будут реально загружены (P=1 → min(W, C); P>1 → P×W).
    pub planned_pockets: u32,
    /// Допуск RAM (жёсткое условие запуска; в GUI — предупреждение).
    pub ram: RamAdmission,
}

/// Сводная валидация конфигурации на заданных характеристиках.
pub fn validate(
    cfg: &ParallelSettings,
    caps: &HardwareCapabilities,
    precision: ModelPrecision,
) -> ParallelValidation {
    let cpu_budget = cfg.max_concurrent_chunks as u64 * cfg.ort_threads as u64;
    ParallelValidation {
        cpu_ok: is_within_cpu_limits(cfg, caps),
        budget_exceeds_cores: cpu_budget > caps.max_processes() as u64,
        cpu_budget,
        planned_pockets: cfg.planned_pockets(),
        ram: ram_admission(cfg, caps, precision),
    }
}

// ============================================================================
// Тесты: подставные характеристики (ТЗ §11.1–11.3), без привязки к железу
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{ParallelProfile, ParallelSettings};

    const FP32: ModelPrecision = ModelPrecision::Fp32;
    const INT8: ModelPrecision = ModelPrecision::Int8;

    fn ps(p: u32, w: u32, c: u32, t: u32) -> ParallelSettings {
        ParallelSettings {
            profile: ParallelProfile::Custom,
            processes: p,
            workers_per_process: w,
            max_concurrent_chunks: c,
            ort_threads: t,
        }
    }

    fn caps(n: u32, total_mb: u64, avail_mb: u64) -> HardwareCapabilities {
        HardwareCapabilities::new(n, Some(total_mb), Some(avail_mb))
    }

    /// Оценка на Pocket по точности (централизованность: одна константа
    /// для GUI, настроек и конвейера).
    #[test]
    fn ram_per_pocket_by_precision() {
        assert_eq!(ram_per_pocket_mb(FP32), 1100);
        assert_eq!(ram_per_pocket_mb(INT8), 700);
    }

    /// ТЗ §11.2: инварианты для всех допустимых конфигураций на N=8/10/18.
    #[test]
    fn invariants_matrix_n8_n10_n18() {
        let n8 = HardwareCapabilities::new(8, None, None);
        for (p, w, c, t) in [(8, 1, 8, 1), (4, 2, 8, 2), (2, 4, 8, 4), (1, 8, 8, 4)] {
            let cfg = ps(p, w, c, t);
            assert!(is_within_cpu_limits(&cfg, &n8), "N=8: {cfg:?}");
        }
        let n10 = HardwareCapabilities::new(10, None, None);
        for (p, w, c, t) in [(10, 1, 10, 1), (5, 2, 10, 2), (2, 5, 10, 4), (1, 10, 10, 4)] {
            let cfg = ps(p, w, c, t);
            assert!(is_within_cpu_limits(&cfg, &n10), "N=10: {cfg:?}");
        }
        let n18 = HardwareCapabilities::new(18, None, None);
        for (p, w, c, t) in [
            (18, 1, 18, 1),
            (9, 2, 18, 2),
            (2, 8, 16, 4),
            (1, 18, 18, 16),
        ] {
            let cfg = ps(p, w, c, t);
            assert!(is_within_cpu_limits(&cfg, &n18), "N=18: {cfg:?}");
        }
        // ТЗ §11.2: P=18, W=8 на 18 ядрах — недопустимо (P×W=144 > N)
        assert!(!is_within_cpu_limits(&ps(18, 8, 144, 1), &n18));
        assert!(!is_within_cpu_limits(&ps(18, 8, 18, 1), &n18));
        // базовые границы
        assert!(!is_within_cpu_limits(&ps(0, 1, 1, 4), &n8));
        assert!(!is_within_cpu_limits(&ps(1, 0, 1, 4), &n8));
        assert!(!is_within_cpu_limits(&ps(1, 1, 0, 4), &n8));
        assert!(!is_within_cpu_limits(&ps(1, 1, 1, 0), &n8));
        assert!(!is_within_cpu_limits(&ps(1, 1, 1, 17), &n8));
        assert!(is_within_cpu_limits(&ps(1, 1, 1, 16), &n8));
    }

    /// ТЗ §11.2: превышение C×T над N — предупреждение, НЕ блокирует
    /// конфигурацию и не уменьшает T.
    #[test]
    fn budget_overflow_warns_but_allows() {
        // N=8, P=2, W=2, C=4, T=4 → бюджет 16 > 8
        let caps = HardwareCapabilities::new(8, Some(16 * 1024), Some(8 * 1024));
        let cfg = ps(2, 2, 4, 4);
        let v = validate(&cfg, &caps, FP32);
        assert!(v.cpu_ok, "инварианты соблюдены");
        assert_eq!(v.cpu_budget, 16);
        assert!(v.budget_exceeds_cores, "предупреждение включено");
        // жёсткие клампы НЕ меняют T и не запрещают конфигурацию
        let mut clamped = cfg;
        assert!(!clamp_to_hardware(&mut clamped, &caps));
        assert_eq!(clamped.ort_threads, 4, "T не уменьшается");
        // ровно по бюджету — предупреждения нет
        let v = validate(&ps(1, 2, 2, 4), &caps, FP32);
        assert!(!v.budget_exceeds_cores, "C×T == N — без предупреждения");
    }

    /// Кламп: приоритет изменённого параметра, зависимые уменьшаются
    /// предсказуемо, независимые не трогаются; переполнения исключены.
    #[test]
    fn clamp_predictable_and_overflow_safe() {
        let caps = HardwareCapabilities::new(8, None, None);
        // P=8 при W=2: W ≤ floor(8/8)=1, C зажимается в 1×8=8; T не тронут
        let mut cfg = ps(8, 2, 16, 7);
        assert!(clamp_to_hardware(&mut cfg, &caps));
        assert_eq!(
            (
                cfg.processes,
                cfg.workers_per_process,
                cfg.max_concurrent_chunks,
                cfg.ort_threads
            ),
            (8, 1, 8, 7),
            "T независим и не меняется"
        );
        // уменьшение P сохраняет легальные W и C как есть
        let mut cfg = ps(2, 4, 4, 4);
        cfg.processes = 1;
        assert!(
            !clamp_to_hardware(&mut cfg, &caps),
            "все значения уже допустимы"
        );
        assert_eq!(
            (
                cfg.processes,
                cfg.workers_per_process,
                cfg.max_concurrent_chunks
            ),
            (1, 4, 4),
            "C ≤ P×W сохранён, не пересчитывается в P×W принудительно"
        );
        // рост P требует уменьшения W: зависимое поле корректируется
        // предсказуемо, C следует за новым P×W
        let mut cfg = ps(2, 4, 8, 4);
        cfg.processes = 8;
        assert!(clamp_to_hardware(&mut cfg, &caps));
        assert_eq!(
            (
                cfg.processes,
                cfg.workers_per_process,
                cfg.max_concurrent_chunks
            ),
            (8, 1, 8)
        );
        // повреждённый конфиг: границы u32 не переполняются
        let mut cfg = ps(u32::MAX, u32::MAX, u32::MAX, u32::MAX);
        assert!(clamp_to_hardware(&mut cfg, &caps));
        assert_eq!(
            (
                cfg.processes,
                cfg.workers_per_process,
                cfg.max_concurrent_chunks,
                cfg.ort_threads
            ),
            (8, 1, 8, 16)
        );
        // однопроцессорная машина: N=1 → P=1, W=1
        let tiny = HardwareCapabilities::new(1, None, None);
        let mut cfg = ps(2, 2, 4, 4);
        assert!(clamp_to_hardware(&mut cfg, &tiny));
        assert_eq!((cfg.processes, cfg.workers_per_process), (1, 1));
        assert_eq!(cfg.max_concurrent_chunks, 1);
    }

    /// Диапазоны ComboBox: P ≤ N; W ≤ floor(N/P) пересчитывается от P;
    /// C ≤ P×W пересчитывается от P и ТЕКУЩЕГО W (выбранное значение
    /// C остаётся, пока допустимо).
    #[test]
    fn combo_ranges_follow_hardware() {
        let caps = HardwareCapabilities::new(18, None, None);
        let r = combo_ranges(&ps(1, 18, 18, 4), &caps);
        assert_eq!(r.max_processes, 18);
        assert_eq!(r.max_workers, 18);
        assert_eq!(r.max_chunks, 18);
        // при малом текущем W предел C следует за ним, а не за wmax
        let r = combo_ranges(&ps(1, 2, 2, 4), &caps);
        assert_eq!(r.max_workers, 18);
        assert_eq!(r.max_chunks, 2);
        // P=4 на N=18: W ≤ 4 (floor 18/4), C ≤ 16
        let r = combo_ranges(&ps(4, 4, 4, 4), &caps);
        assert_eq!(r.max_workers, 4);
        assert_eq!(r.max_chunks, 16);
        // P=9: W ≤ 2, C ≤ 18
        let r = combo_ranges(&ps(9, 2, 2, 2), &caps);
        assert_eq!(r.max_workers, 2);
        assert_eq!(r.max_chunks, 18);
    }

    /// ТЗ §5.4/§11.3: P=1,W=8,C=2 загружает 2 Pocket, P=2,W=4,C=2 — все 8.
    #[test]
    fn ram_uses_planned_pockets_semantics() {
        let m8 = caps(8, 16 * 1024, 16 * 1024);
        // P=1, W=8, C=2 → 2×1100+1500 = 3700
        let req = estimate_ram_required_mb(&ps(1, 8, 2, 4), FP32);
        assert_eq!(req, 2 * 1100);
        // P=2, W=4, C=2 → 8×1100 = 8800
        let req = estimate_ram_required_mb(&ps(2, 4, 2, 4), FP32);
        assert_eq!(req, 8 * 1100);
        // INT8 легче ровно на оценку точности
        assert_eq!(estimate_ram_required_mb(&ps(2, 4, 2, 4), INT8), 8 * 700);
        // резерв входит в требуемое при проверке допуска
        let adm = ram_admission(&ps(2, 4, 2, 4), &m8, FP32);
        assert_eq!(adm.required_mb, 8 * 1100 + RAM_RESERVE_MB);
        assert!(adm.fits && adm.measured);
    }

    /// Матрица ТЗ §11.1: CPU/RAM × FP32/INT8 — допуск и отказ.
    #[test]
    fn ram_admission_matrix() {
        // (ядра, RAM ГБ): 8/8, 8/16, 10/16, 10/24, 15/24, 18/48, 32/128, 64/256
        let machines = [
            (8u32, 8u64),
            (8, 16),
            (10, 16),
            (10, 24),
            (15, 24),
            (18, 48),
            (32, 128),
            (64, 256),
        ];
        for (n, ram_gb) in machines {
            let total = ram_gb * 1024;
            // доступно вся установленная (наихудший для проверки пределов не нужен
            // — нехватка отдельно ниже); проверяем максимальные конфигурации
            let big = HardwareCapabilities::new(n, Some(total), Some(total));
            for precision in [FP32, INT8] {
                // максимум Pocket = N; C=T=1 — минимальный бюджет
                let max_cfg = ps(n, 1, n, 1);
                let mut clamped = max_cfg;
                clamp_to_hardware(&mut clamped, &big);
                assert!(is_within_cpu_limits(&clamped, &big));
                let adm = ram_admission(&clamped, &big, precision);
                let per = ram_per_pocket_mb(precision);
                assert_eq!(adm.required_mb, n as u64 * per + RAM_RESERVE_MB);
                let expect_fits = total >= n as u64 * per + RAM_RESERVE_MB;
                assert_eq!(adm.fits, expect_fits, "N={n} RAM={ram_gb}ГБ {precision:?}");
                // допустим и симметричный однопроцессный вариант
                let one = ps(1, n, n, 1);
                let mut cl = one;
                clamp_to_hardware(&mut cl, &big);
                assert!(is_within_cpu_limits(&cl, &big));
                assert_eq!(cl.planned_pockets(), n);
            }
        }
        // 8 ГБ FP32 на максимуме (8 Pocket) не помещается: 8×1100+1500=10300
        let m = caps(8, 8 * 1024, 8 * 1024);
        let mut cfg = ps(8, 1, 8, 1);
        clamp_to_hardware(&mut cfg, &m);
        let adm = ram_admission(&cfg, &m, FP32);
        assert!(!adm.fits, "8×FP32 + резерв > 8 ГБ");
        assert_eq!(adm.required_mb, 10_300);
        // …но INT8: 8×700+1500=7100 ≤ 8192 — помещается
        assert!(ram_admission(&cfg, &m, INT8).fits);
        // …и FP32 с 5 Pocket: 5×1100+1500=7000 ≤ 8192
        let mut smaller = ps(5, 1, 5, 1);
        clamp_to_hardware(&mut smaller, &m);
        assert!(ram_admission(&smaller, &m, FP32).fits);
    }

    /// ТЗ §11.3: доступная RAM меньше установленной — конфигурации
    /// отказываются по ДОСТУПНОЙ, а не по установленной; влияние резерва.
    #[test]
    fn ram_available_less_than_total_and_reserve_effect() {
        // 16 ГБ установлено, свободно 4 ГБ: 3 Pocket FP32 (4800) не проходят
        let busy = caps(8, 16 * 1024, 4 * 1024);
        let cfg = ps(2, 2, 4, 2); // 4×1100=4400, с резервом 5900 > 4096
        assert!(!ram_admission(&cfg, &busy, FP32).fits);
        // 2 Pocket (2200+1500=3700 ≤ 4096) — проходят
        assert!(ram_admission(&ps(1, 2, 2, 2), &busy, FP32).fits);
        // без резерва 4400 МиБ > 4096 МиБ всё равно не влезли бы: в этом
        // сценарии отказ не «из-за резерва», а из-за самих Pocket
        // точно на границе: required == available → допустимо (≥)
        let edge = caps(8, 16 * 1024, 2 * 1100 + RAM_RESERVE_MB);
        assert!(ram_admission(&ps(1, 2, 2, 2), &edge, FP32).fits);
        let below = caps(8, 16 * 1024, 2 * 1100 + RAM_RESERVE_MB - 1);
        assert!(!ram_admission(&ps(1, 2, 2, 2), &below, FP32).fits);
    }

    /// ТЗ §5.5/§11.3: неизвестная доступная RAM — консервативный fallback
    /// (половина установленной; без неё — документированная константа);
    /// отсутствие информации не означает неограниченную память.
    #[test]
    fn ram_unknown_uses_conservative_fallback() {
        // доступной нет, установлено 16 ГБ → считаем 8 ГБ доступными
        let half = HardwareCapabilities::new(8, Some(16 * 1024), None);
        let adm = ram_admission(&ps(1, 4, 4, 4), &half, FP32);
        assert!(!adm.measured);
        assert_eq!(adm.available_mb, 8 * 1024);
        assert!(adm.fits, "4×1100+1500=5900 ≤ 8192");
        // невлезающая конфигурация отказывается и на fallback-оценке
        let adm = ram_admission(&ps(2, 4, 8, 4), &half, FP32);
        assert!(
            !adm.fits,
            "8×1100+1500 > 8192 — отсутствие данных не отменяет лимит"
        );
        // неизвестно всё → константа 4096 МиБ
        let nothing = HardwareCapabilities::new(8, None, None);
        let adm = ram_admission(&ps(1, 2, 2, 4), &nothing, FP32);
        assert!(!adm.measured);
        assert_eq!(adm.available_mb, RAM_ASSUMED_AVAILABLE_MB);
        assert!(adm.fits, "3700 ≤ 4096");
        let adm = ram_admission(&ps(1, 4, 4, 4), &nothing, FP32);
        assert!(!adm.fits, "5900 > 4096 — консервативный лимит действует");
    }

    /// Сообщения: требуемый/доступный объём и рекомендация присутствуют.
    #[test]
    fn ram_messages_are_informative() {
        let busy = caps(8, 16 * 1024, 4 * 1024);
        let cfg = ps(2, 2, 4, 2);
        let adm = ram_admission(&cfg, &busy, FP32);
        assert!(!adm.fits);
        let msg = adm.refusal_message(&cfg, FP32);
        assert!(msg.contains("Недостаточно оперативной памяти"), "{msg}");
        assert!(msg.contains("ГБ"), "объёмы названы: {msg}");
        assert!(
            msg.contains("4 загружаемых Pocket"),
            "число Pocket названо: {msg}"
        );
        assert!(msg.contains("P×W = 4"), "настроенное число названо: {msg}");
        assert!(msg.contains("INT8"), "предложение INT8 есть: {msg}");
        assert!(
            adm.short_line().contains("доступно"),
            "{}",
            adm.short_line()
        );
        // fallback-оценка явно помечена
        let nothing = HardwareCapabilities::new(8, None, None);
        let adm = ram_admission(&ps(1, 1, 1, 4), &nothing, FP32);
        assert!(
            adm.short_line().contains("консервативная"),
            "{}",
            adm.short_line()
        );
    }

    /// Разбор диагностического переопределения SHTORM_GUI_RAM_ASSUME_MB
    /// (чистая функция; само окружение тесты этого модуля не меняют —
    /// параллельные тесты не зависят от порядка). Сквозная проверка
    /// «detect() чтит переопределение» — в тестах production-путей job.rs,
    /// где значение задаётся только в безопасную сторону (с запасом RAM).
    #[test]
    fn parse_assumed_ram_mb_values() {
        assert_eq!(parse_assumed_ram_mb("3000"), Some(3000));
        assert_eq!(parse_assumed_ram_mb(" 65536\n"), Some(65536));
        assert_eq!(parse_assumed_ram_mb("0"), None, "ноль — не оценка");
        assert_eq!(parse_assumed_ram_mb("3*000"), None, "мусор игнорируется");
        assert_eq!(parse_assumed_ram_mb("-1"), None);
        assert_eq!(parse_assumed_ram_mb(""), None);
    }

    /// Реальное железо: платформенные функции измерения согласованы
    /// (отдельно от detect(): в юнит-тестах крейта detect() возвращает
    /// детерминированные характеристики — см. TEST_DEFAULT_*).
    #[test]
    #[cfg(target_os = "macos")]
    fn platform_memory_measurement_is_sane() {
        assert!(logical_cpus() >= 1, "N от ОС");
        let total = total_ram_mb().expect("hw.memsize доступен на macOS");
        let avail = available_ram_mb().expect("host_statistics64 доступен");
        assert!(avail <= total, "доступная ≤ установленной");
        assert!(avail > 0);
        // оценка reclaimable: сравнение с vm_stat по порядку величины не
        // проверяется (плавает) — консистентность полей достаточна
    }

    /// detect() в тестовых сборках крейта: детерминированные
    /// характеристики (N=8, RAM 16 ГиБ) — production-тесты не зависят
    /// от машины; переопределение SHTORM_GUI_RAM_ASSUME_MB приоритетнее.
    #[test]
    fn detect_test_default_is_deterministic() {
        let caps = HardwareCapabilities::detect();
        assert_eq!(caps.logical_cpus, TEST_DEFAULT_LOGICAL_CPUS);
        assert_eq!(caps.available_ram_mb, Some(TEST_DEFAULT_RAM_MB));
        assert_eq!(caps.total_ram_mb, Some(TEST_DEFAULT_RAM_MB));
    }

    /// Сводная валидация: все поля согласованы.
    #[test]
    fn validate_aggregates() {
        let caps = caps(8, 16 * 1024, 4 * 1024);
        let v = validate(&ps(1, 2, 2, 4), &caps, FP32);
        assert!(v.cpu_ok);
        assert_eq!(v.cpu_budget, 8);
        assert!(!v.budget_exceeds_cores);
        assert_eq!(v.planned_pockets, 2);
        assert!(v.ram.fits);
        // C×T=16 > N=8 и RAM впритык: предупреждение бюджета + отказ RAM
        let v = validate(&ps(1, 2, 2, 8), &caps, INT8);
        assert!(v.budget_exceeds_cores);
        assert!(v.ram.fits, "INT8 на 4 Pocket при 4 ГБ проходит");
        let v = validate(&ps(2, 4, 8, 2), &caps, FP32);
        assert!(!v.ram.fits, "8×1100+1500 > 4096");
        assert_eq!(v.planned_pockets, 8);
    }
}
