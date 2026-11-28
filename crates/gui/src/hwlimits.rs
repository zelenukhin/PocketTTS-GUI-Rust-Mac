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
    /// Снять характеристики реальной машины. Динамическая оценка RAM
    /// кэшируется ~1.5 с: GUI опрашивает её каждый кадр, а более частое
    /// измерение не добавляет информации (память меняется медленнее).
    /// Перед запуском синтеза используется `detect_fresh()` — без кэша.
    pub fn detect() -> Self {
        Self::detect_inner(false)
    }

    /// Свежие характеристики непосредственно перед стартом задания:
    /// динамическая оценка RAM измеряется заново (ТЗ §5.5), статические
    /// CPU/объём установленной RAM берутся из кэша процесса.
    pub fn detect_fresh() -> Self {
        Self::detect_inner(true)
    }

    /// Production: статические поля из кэша, RAM — из кэша (TTL) или свежая.
    #[cfg(not(test))]
    fn detect_inner(fresh: bool) -> Self {
        // Диагностическое переопределение (только production-сборка; в
        // тестах используется инъекция caps — R9: никаких process-global
        // переменных, влияющих на параллельные тесты).
        if let Some(assumed) = assumed_available_ram_mb() {
            let mut caps = Self {
                logical_cpus: logical_cpus(),
                total_ram_mb: total_ram_mb(),
                available_ram_mb: Some(assumed),
            };
            if caps.total_ram_mb.is_none_or(|t| t < assumed) {
                caps.total_ram_mb = Some(assumed);
            }
            return caps;
        }
        Self {
            logical_cpus: logical_cpus(),
            total_ram_mb: total_ram_mb(),
            available_ram_mb: available_ram_mb_cached(fresh),
        }
    }

    /// Тестовая сборка крейта: детерминированные характеристики по
    /// умолчанию (N=8, 16 ГиБ) — production-пути не зависят от текущей
    /// загрузки машины. Сценарии с другой RAM/ядрами задаются ЯВНОЙ
    /// инъекцией (`with_injected_caps`), а не переменной окружения:
    /// process-global env наблюдали параллельные тесты (R9).
    #[cfg(test)]
    fn detect_inner(fresh: bool) -> Self {
        let _ = fresh; // кэш в тестах не нужен: значения детерминированы
        if let Some(caps) = injected_caps() {
            return caps;
        }
        Self {
            logical_cpus: TEST_DEFAULT_LOGICAL_CPUS,
            total_ram_mb: Some(TEST_DEFAULT_RAM_MB),
            available_ram_mb: Some(TEST_DEFAULT_RAM_MB),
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
    /// ответа: МИНИМУМ из половины установленного объёма и фиксированного
    /// потолка 4 ГиБ (R3: «половина установленной» на 64-ГиБ машине под
    /// нагрузкой — 32 ГиБ — не консервативна). При полном отсутствии
    /// информации — та же константа. Отсутствие оценки НИКОГДА не
    /// трактуется как неограниченная память.
    pub fn conservative_available_mb(&self) -> u64 {
        self.total_ram_mb
            .map(|t| (t / 2).min(RAM_ASSUMED_AVAILABLE_MB))
            .unwrap_or(RAM_ASSUMED_AVAILABLE_MB)
    }
}

// R9: инъекция аппаратных характеристик на время вызова (thread-local —
// параллельные тесты не видят чужих значений). Production-код инъекцию
// не использует.
#[cfg(test)]
thread_local! {
    static INJECTED_CAPS: std::cell::RefCell<Option<HardwareCapabilities>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn injected_caps() -> Option<HardwareCapabilities> {
    INJECTED_CAPS.with(|c| c.borrow().clone())
}

/// Инъекция характеристик до конца области видимости (R9): guard
/// восстанавливает предыдущее значение на Drop.
#[cfg(test)]
pub struct CapsInjection(Option<HardwareCapabilities>);

#[cfg(test)]
impl Drop for CapsInjection {
    fn drop(&mut self) {
        INJECTED_CAPS.with(|c| *c.borrow_mut() = self.0.take());
    }
}

#[cfg(test)]
pub fn inject_caps(caps: HardwareCapabilities) -> CapsInjection {
    let previous = INJECTED_CAPS.with(|c| c.borrow_mut().replace(caps));
    CapsInjection(previous)
}

/// Выполнить замыкание с подставными характеристиками (R9). Вложенные
/// вызовы восстанавливают предыдущее значение.
#[cfg(test)]
pub fn with_injected_caps<R>(caps: HardwareCapabilities, f: impl FnOnce() -> R) -> R {
    let _guard = inject_caps(caps);
    f()
}

/// Реальные системные измерения даже в тестовой сборке — для явно
/// запускаемых real-тестов (`--ignored`, по одному устройству на процесс).
#[cfg(test)]
pub fn detect_measured() -> HardwareCapabilities {
    HardwareCapabilities {
        logical_cpus: logical_cpus(),
        total_ram_mb: total_ram_mb(),
        available_ram_mb: measure_available_ram_mb(),
    }
}

/// N — логические ядра CPU (статическая характеристика: кэшируется на
/// процесс). `available_parallelism` — решение ОС для текущего процесса
/// (учитывает affinity); при недоступности — консервативное 1 ядро.
fn logical_cpus() -> u32 {
    static CACHE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *CACHE.get_or_init(|| {
        std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(1)
    })
}

/// Диагностическое переопределение оценки доступной RAM (МиБ) через
/// `SHTORM_GUI_RAM_ASSUME_MB` — только production-сборка (ручная
/// диагностика допуска); некорректное/неположительное значение
/// игнорируется.
#[cfg(not(test))]
fn assumed_available_ram_mb() -> Option<u64> {
    parse_assumed_ram_mb(&std::env::var("SHTORM_GUI_RAM_ASSUME_MB").ok()?)
}

/// Чистый разбор значения переопределения (пробелы вокруг допустимы;
/// ноль и мусор игнорируются).
#[cfg_attr(test, allow(dead_code))]
fn parse_assumed_ram_mb(raw: &str) -> Option<u64> {
    raw.trim().parse::<u64>().ok().filter(|v| *v > 0)
}

/// Детерминированные характеристики юнит-тестов крейта (cfg(test)):
/// N=8 и 16 ГиБ RAM — типовая машина разработки; тесты, которым нужны
/// другие значения, используют `with_injected_caps`/`HardwareCapabilities::new`.
#[cfg(test)]
const TEST_DEFAULT_LOGICAL_CPUS: u32 = 8;
#[cfg(test)]
const TEST_DEFAULT_RAM_MB: u64 = 16 * 1024;

// ============================================================================
// 2. Системные API памяти
// ============================================================================

/// Полный объём физической памяти, МиБ (статическая характеристика:
/// кэшируется на процесс — sysctl вызывается один раз).
#[cfg(target_os = "macos")]
fn total_ram_mb() -> Option<u64> {
    static CACHE: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *CACHE.get_or_init(|| {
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
    })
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

/// Уровень давления памяти macOS (`kern.memorystatus_vm_pressure_level`):
/// 1 normal, 2 warning, 4 critical (XNU memorystatus). Неизвестный/ошибочный
/// ответ трактуется консервативно (см. `estimate_available_mb_pure`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryPressure {
    Normal,
    Warning,
    Critical,
    Unknown,
}

/// Снимок счётчиков памяти (чистые данные для модели — инъекционно
/// тестируется без системных API).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemorySnapshot {
    pub page_size: u64,
    /// `free_count` — свободные страницы; speculative УЖЕ входят в
    /// free_count (SDK mach/vm_statistics.h).
    pub free_pages: u64,
    /// `inactive_count` — очередь inactive (включает anonymous-страницы).
    pub inactive_pages: u64,
    /// `external_page_count` — все file-backed резидентные страницы
    /// (по всем очередям; XNU). Верхняя граница file-backed части inactive.
    pub external_pages: u64,
    /// `purgeable_count` — РЕЗИДЕНТНЫЕ volatile-purgeable страницы, уже
    /// входящие в active/inactive (XNU vm_resident.c). Отдельно НЕ
    /// складывается (R2: двойной учёт).
    pub purgeable_pages: u64,
    /// `speculative_count` — уже в free_count, отдельно не складывается.
    pub speculative_pages: u64,
    /// `compressor_page_count` — занято компрессором (не «доступно»).
    pub compressor_pages: u64,
    pub pressure: MemoryPressure,
    pub swap_total_mb: u64,
    pub swap_avail_mb: u64,
}

/// Чистая консервативная модель доступной RAM (R2/R3):
/// 1) `free_count` — доступно немедленно;
/// 2) `inactive` учитывается file-backed частью
///    `min(inactive, external)` — такие страницы вытесняются без записи в
///    swap; anonymous-часть inactive — ТОЛЬКО в пределах свободного swap
///    (`vm.swapusage.xsu_avail`): больше, чем туда поместится, не
///    обещается (macOS умеет растить swap, но рост не предполагается);
/// 3) `purgeable` не добавляется: это счётчик резидентных страниц, уже
///    входящих в active/inactive (прежняя формула free+inactive+purgeable
///    дважды считала purgeable-inactive и добавляла purgeable-active);
/// 4) давление: Normal/Warning — reclaim разрешён; Critical и неизвестное
///    давление (отказ API) — только free. Warning сам по себе не обнуляет
///    оценку: иначе на любой загруженной машине (давление warning —
///    обычное состояние при активном swap) приложение отказывало бы даже
///    1 Pocket; при исчерпанном swap anonymous-кредит автоматически 0;
/// 5) speculative не добавляется (уже в free); compressor не считается
///    доступным.
///
/// Оценка — НЕ гарантия отсутствия OOM: она снимается до загрузки Pocket,
/// возможно конкурентное потребление памяти другими процессами; резерв
/// `RAM_RESERVE_MB` покрывает остаточную погрешность.
pub fn estimate_available_mb_pure(s: &MemorySnapshot) -> u64 {
    let to_mb = |pages: u64| pages.saturating_mul(s.page_size) / (1024 * 1024);
    let free = to_mb(s.free_pages);
    let reclaimable = match s.pressure {
        MemoryPressure::Normal | MemoryPressure::Warning => true,
        // Critical/Unknown: система уже под давлением или состояние
        // неизвестно — reclaim не обещается.
        MemoryPressure::Critical | MemoryPressure::Unknown => false,
    };
    if !reclaimable {
        return free;
    }
    let file_backed_inactive = s.inactive_pages.min(s.external_pages);
    // Anonymous inactive: только в пределах СВОБОДНОГО swap (байты →
    // страницы). Swap исчерпан → кредит 0 (file-backed всё равно доступен).
    let anon_inactive = s.inactive_pages.saturating_sub(file_backed_inactive);
    let swap_credit_pages = s
        .swap_avail_mb
        .saturating_mul(1024 * 1024)
        .checked_div(s.page_size.max(1))
        .unwrap_or(0);
    let anon_reclaim = anon_inactive.min(swap_credit_pages);
    free.saturating_add(to_mb(file_backed_inactive))
        .saturating_add(to_mb(anon_reclaim))
}

/// Свежая оценка доступной RAM, МиБ (без кэша).
#[cfg(target_os = "macos")]
fn measure_available_ram_mb() -> Option<u64> {
    Some(estimate_available_mb_pure(&memory_snapshot()?))
}

/// Снимок `host_statistics64(HOST_VM_INFO64)` + давление + swap.
#[cfg(target_os = "macos")]
fn memory_snapshot() -> Option<MemorySnapshot> {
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
    // send-right хоста возвращается в любом исходе: без deallocate refcount
    // порта рос бы безгранично при частых опросах.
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
    let pressure = memory_pressure_level().unwrap_or(MemoryPressure::Unknown);
    let (swap_total_mb, swap_avail_mb) = swap_usage_mb().unwrap_or((0, 0));
    Some(MemorySnapshot {
        page_size: page as u64,
        free_pages: stats.free_count as u64,
        inactive_pages: stats.inactive_count as u64,
        external_pages: stats.external_page_count as u64,
        purgeable_pages: stats.purgeable_count as u64,
        speculative_pages: stats.speculative_count as u64,
        compressor_pages: stats.compressor_page_count as u64,
        pressure,
        swap_total_mb,
        swap_avail_mb,
    })
}

/// `kern.memorystatus_vm_pressure_level` → давление; ошибка API — None
/// (модель считает это консервативно, как Warning).
#[cfg(target_os = "macos")]
fn memory_pressure_level() -> Option<MemoryPressure> {
    let mut level: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>() as libc::size_t;
    let name = b"kern.memorystatus_vm_pressure_level\0";
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr().cast(),
            &mut level as *mut _ as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    Some(match level {
        1 => MemoryPressure::Normal,
        2 => MemoryPressure::Warning,
        4 => MemoryPressure::Critical,
        _ => MemoryPressure::Unknown,
    })
}

/// `vm.swapusage` (xsw_usage: total/avail/used в байтах) → (total, avail) МиБ.
#[cfg(target_os = "macos")]
fn swap_usage_mb() -> Option<(u64, u64)> {
    let mut usage: libc::xsw_usage = unsafe { std::mem::zeroed() };
    let mut size = std::mem::size_of::<libc::xsw_usage>() as libc::size_t;
    let name = b"vm.swapusage\0";
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr().cast(),
            &mut usage as *mut _ as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size < std::mem::size_of::<libc::xsw_usage>() as libc::size_t {
        return None;
    }
    Some((
        usage.xsu_total / (1024 * 1024),
        usage.xsu_avail / (1024 * 1024),
    ))
}

/// Динамическая оценка RAM с коротким кэшем (GUI опрашивает каждый кадр);
/// `fresh` — принудительное измерение перед запуском задания.
#[cfg(not(test))]
fn available_ram_mb_cached(fresh: bool) -> Option<u64> {
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    const TTL: Duration = Duration::from_millis(1500);
    type RamCache = Mutex<Option<(Instant, Option<u64>)>>;
    static CACHE: OnceLock<RamCache> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if !fresh {
        if let Ok(g) = cache.lock() {
            if let Some((at, value)) = *g {
                if at.elapsed() < TTL {
                    return value;
                }
            }
        }
    }
    let value = measure_available_ram_mb();
    if let Ok(mut g) = cache.lock() {
        *g = Some((Instant::now(), value));
    }
    value
}

/// Полный объём физической памяти, МиБ (Windows — GlobalMemoryStatusEx).
#[cfg(windows)]
fn total_ram_mb() -> Option<u64> {
    static CACHE: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *CACHE.get_or_init(|| global_memory_status().map(|st| st.ullTotalPhys / (1024 * 1024)))
}

/// Оценка доступной RAM, МиБ (Windows — ullAvailPhys; прежний механизм
/// G6.6 сохранён: это уже консервативная системная оценка доступного).
#[cfg(windows)]
fn measure_available_ram_mb() -> Option<u64> {
    global_memory_status().map(|st| st.ullAvailPhys / (1024 * 1024))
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
fn measure_available_ram_mb() -> Option<u64> {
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

    /// C < P×W — допустимая конфигурация (C только ограничивает
    /// параллелизм, Pocket не создаёт); кламп не поднимает C до P×W.
    #[test]
    fn c_less_than_total_pockets_is_valid() {
        let caps = HardwareCapabilities::new(8, None, None);
        let mut cfg = ps(2, 2, 1, 4); // C=1 < P×W=4
        assert!(is_within_cpu_limits(&cfg, &caps));
        assert!(!clamp_to_hardware(&mut cfg, &caps), "менять нечего");
        assert_eq!(cfg.max_concurrent_chunks, 1, "C не поднимается до P×W");
        // переполнение u32: отвергается без паники; кламп делает допустимой
        let mut huge = ps(u32::MAX, u32::MAX, u32::MAX, u32::MAX);
        assert!(!is_within_cpu_limits(&huge, &caps));
        assert!(clamp_to_hardware(&mut huge, &caps));
        assert!(is_within_cpu_limits(&huge, &caps));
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

    /// ТЗ §5.5/§11.3 + R3: неизвестная доступная RAM — консервативный
    /// fallback: МИНИМУМ из половины установленной и потолка 4 ГиБ (на
    /// 64-ГиБ машине половина не консервативна); без объёма — та же
    /// константа. Отсутствие информации не означает неограниченную память.
    #[test]
    fn ram_unknown_uses_conservative_fallback() {
        // доступной нет, установлено 16 ГБ → min(8 ГБ, 4 ГБ) = 4 ГБ
        let half = HardwareCapabilities::new(8, Some(16 * 1024), None);
        let adm = ram_admission(&ps(1, 2, 2, 4), &half, FP32);
        assert!(!adm.measured);
        assert_eq!(adm.available_mb, RAM_ASSUMED_AVAILABLE_MB);
        assert!(adm.fits, "2×1100+1500=3700 ≤ 4096");
        // невлезающая конфигурация отказывается и на fallback-оценке
        let adm = ram_admission(&ps(1, 4, 4, 4), &half, FP32);
        assert!(
            !adm.fits,
            "4×1100+1500=5900 > 4096 — отсутствие данных не отменяет лимит"
        );
        // 64-ГиБ машина под нагрузкой: половина (32 ГБ) НЕ считается
        // доступной — потолок 4 ГБ сохраняется
        let big = HardwareCapabilities::new(64, Some(64 * 1024), None);
        assert_eq!(big.conservative_available_mb(), RAM_ASSUMED_AVAILABLE_MB);
        // маленькая машина: половина меньше потолка — берётся половина
        let small = HardwareCapabilities::new(4, Some(4 * 1024), None);
        assert_eq!(small.conservative_available_mb(), 2 * 1024);
        // неизвестно всё → константа 4096 МиБ
        let nothing = HardwareCapabilities::new(8, None, None);
        let adm = ram_admission(&ps(1, 2, 2, 4), &nothing, FP32);
        assert!(!adm.measured);
        assert_eq!(adm.available_mb, RAM_ASSUMED_AVAILABLE_MB);
        assert!(adm.fits, "3700 ≤ 4096");
        let adm = ram_admission(&ps(1, 4, 4, 4), &nothing, FP32);
        assert!(!adm.fits, "5900 > 4096 — консервативный лимит действует");
    }

    // ===== R2/R3: чистая модель доступной RAM (инъекционные данные) =====

    const PAGE: u64 = 16 * 1024;
    fn snap(free: u64, inactive: u64, external: u64, purgeable: u64) -> MemorySnapshot {
        MemorySnapshot {
            page_size: PAGE,
            free_pages: free,
            inactive_pages: inactive,
            external_pages: external,
            purgeable_pages: purgeable,
            speculative_pages: 0,
            compressor_pages: 0,
            pressure: MemoryPressure::Normal,
            swap_total_mb: 0,
            swap_avail_mb: 0,
        }
    }
    fn mb(pages: u64) -> u64 {
        pages * PAGE / (1024 * 1024)
    }

    /// R2 RED/GREEN: purgeable НЕ участвует в оценке (это счётчик
    /// резидентных страниц, уже входящих в active/inactive). RED на прежней
    /// формуле free+inactive+purgeable: результат менялся от purgeable.
    #[test]
    fn purgeable_is_never_double_counted() {
        let a = snap(1000, 2000, 3000, 0);
        let b = snap(1000, 2000, 3000, 5000);
        assert_eq!(
            estimate_available_mb_pure(&a),
            estimate_available_mb_pure(&b),
            "purgeable уже входит в очереди и не добавляется"
        );
        // speculative уже в free_count — поле не влияет
        let mut c = a;
        c.speculative_pages = 9999;
        assert_eq!(
            estimate_available_mb_pure(&a),
            estimate_available_mb_pure(&c)
        );
        // формула = free + file-backed inactive (min(inactive, external))
        // min(inactive=2000, external=3000) = 2000
        assert_eq!(estimate_available_mb_pure(&a), mb(1000) + mb(2000));
    }

    /// R3: anonymous inactive не обещается — учитывается только
    /// file-backed часть; при давлении/исчерпанном swap — только free.
    #[test]
    fn available_model_is_conservative() {
        // inactive=5000, file-backed всего 1000 → считается 1000, не 5000
        let s = snap(1000, 5000, 1000, 0);
        assert_eq!(estimate_available_mb_pure(&s), mb(1000) + mb(1000));
        // critical/unknown → только free (reclaim не обещается)
        for pressure in [MemoryPressure::Critical, MemoryPressure::Unknown] {
            let mut s = snap(1000, 5000, 5000, 0);
            s.pressure = pressure;
            assert_eq!(
                estimate_available_mb_pure(&s),
                mb(1000),
                "давление {pressure:?}: reclaim не обещается"
            );
        }
        // warning: file-backed inactive учитывается (warning — обычное
        // состояние машины с активным swap)
        let mut s = snap(1000, 5000, 5000, 0);
        s.pressure = MemoryPressure::Warning;
        assert_eq!(estimate_available_mb_pure(&s), mb(1000) + mb(5000));
        // anonymous inactive сверх file-backed: кредит ограничен свободным
        // swap; swap исчерпан → кредита нет, file-backed остаётся
        let mut s = snap(1000, 5000, 2000, 0); // anon inactive = 3000
        s.pressure = MemoryPressure::Warning;
        assert_eq!(estimate_available_mb_pure(&s), mb(1000) + mb(2000));
        s.swap_total_mb = 4096;
        s.swap_avail_mb = 0;
        assert_eq!(estimate_available_mb_pure(&s), mb(1000) + mb(2000));
        // свободный swap меньше anonymous inactive → кредит = swap
        s.swap_avail_mb = 16; // 16 МиБ = 1024 страницы по 16 КиБ
        assert_eq!(
            estimate_available_mb_pure(&s),
            mb(1000) + mb(2000) + mb(1024)
        );
        // swap с запасом → весь anonymous inactive учтён
        s.swap_avail_mb = 1024;
        assert_eq!(
            estimate_available_mb_pure(&s),
            mb(1000) + mb(2000) + mb(3000)
        );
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
        let avail = measure_available_ram_mb().expect("host_statistics64 доступен");
        assert!(avail <= total, "доступная ≤ установленной");
        assert!(avail > 0);
        // Счётчики снимка согласованы; давление и swap читаются.
        let s = memory_snapshot().expect("снимок памяти");
        assert_eq!(s.page_size as i64, unsafe {
            libc::sysconf(libc::_SC_PAGESIZE)
        });
        assert!(s.free_pages > 0);
        assert!(s.external_pages > 0);
        assert_ne!(s.pressure, MemoryPressure::Unknown, "давление читается");
        // purgeable не влияет на итог (R2) — модель уже проверена above;
        // здесь достаточно, что снимок даёт те же поля, что и оценка.
        assert_eq!(estimate_available_mb_pure(&s), avail);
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
