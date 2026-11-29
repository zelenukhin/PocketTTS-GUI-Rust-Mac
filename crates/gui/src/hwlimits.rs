//! G6.8: динамические аппаратные ограничения параллелизма P/W/C/T.
//!
//! Единая модель для GUI, валидации настроек и production-конвейера:
//! жёсткие диапазоны определяются реальными характеристиками компьютера
//! (логические ядра CPU), а не фиксированными константами. Оценка доступной
//! RAM снимается системными API в момент отображения/запуска и повторно
//! непосредственно перед стартом задания.
//!
//! Разделение слоёв (ТЗ §6):
//! 1. `HardwareCapabilities::detect()` — характеристики реального железа;
//! 2. чистая вычислительная логика (`clamp_to_hardware`,
//!    `is_within_cpu_limits`, `combo_ranges`, `assess_ram`) —
//!    детерминированно тестируется на подставных характеристиках;
//! 3. валидация конфигурации (`validate`) + формирование предупреждений;
//! 4. оценка RAM перед запуском — `assess_ram` на свежих характеристиках
//!    (GUI и конвейер вызывают одну и ту же функцию).
//!
//! Правила (ТЗ §4):
//! - `1 ≤ P ≤ N` (N — логические ядра CPU);
//! - `1 ≤ W ≤ floor(N / P)`, суммарно `P × W ≤ N`;
//! - `1 ≤ C ≤ P × W` (при изменении P/W диапазон C пересчитывается);
//! - `1 ≤ T ≤ 16` — ORT-потоки НЕ связаны с числом процессов/воркеров;
//! - `C × T ≤ N` — рекомендация: превышение даёт неблокирующее
//!   предупреждение, но не запрещает конфигурацию и не уменьшает T.
//!
//! **RAM — предупреждение, а не условие запуска** (RAM ADVISORY HOTFIX,
//! PR №3; до v1.2 включительно оценка была жёстким допуском — история в
//! docs/PARALLEL_LIMITS.md). Оценка доступной памяти macOS — эвристика
//! (`estimate_available_mb_pure`): при обычной фоновой нагрузке она
//! занижает доступную память и в v1.2 блокировала даже один Pocket. Теперь
//! `assess_ram` даёт приблизительные диагностические ориентиры, а
//! `RamAssessment::advisory` — предупреждение о риске замедления, подкачки
//! (swap) или аварийного завершения. Валидное задание по оценке не
//! запрещается и не подменяется; жёсткими остаются только структурные
//! инварианты P/W/C/T (`is_within_cpu_limits`).
//!
//! Ориентиры RAM централизованы здесь и используются везде: один Pocket
//! ≈ 1100 МиБ FP32 / 700 МиБ INT8, резерв 1500 МиБ для GUI/ОС/кодирования
//! звука. Это ПРИБЛИЗИТЕЛЬНАЯ оценка с запасом (замеры RSS:
//! docs/CPU_BATCH_WORKERS_RESEARCH.md и out/parallel_bench), а не
//! фактическая потребность в физической памяти (G6.9: физический footprint
//! ≈0.37–0.43 ГиБ на Pocket).

use crate::settings::ParallelSettings;
use shtorm_engine::ModelPrecision;

/// Верхняя граница intra-op потоков ORT на одну сессию (существующий
/// диапазон T, не связан с числом ядер и конфигурацией P/W/C).
pub const ORT_THREADS_MAX: u32 = 16;

/// Протокольный санитарный предел числа воркеров в кадре Init (R11):
/// защита дочернего процесса от повреждённого/чужого кадра (аллокации под
/// 4096 воркеров × 5 ONNX-сессий). Это НЕ аппаратный лимит, но GUI обязан
/// не предлагать недостижимую топологию: `max_workers_per_process` и
/// `is_within_cpu_limits` используют этот же предел, поэтому W в диапазонах
/// ComboBox всегда принимается дочерним процессом. Значение 256 с запасом
/// покрывает легальные many-core машины (W ≤ N/P ≤ N).
pub const MAX_IPC_WORKERS: usize = 256;

/// Приблизительный ориентир RAM одного Pocket (5 ONNX-сессий), МиБ — по
/// замерам RSS docs/CPU_BATCH_WORKERS_RESEARCH.md (§4/§11) и M1-бенчмарка
/// out/parallel_bench (P1W1 RSS 1091 МБ FP32; P2W2 — 3717 МБ ≤ 4×1100,
/// т.е. ориентир с запасом покрывает и накладные расходы процессов/IPC).
/// Это оценка «с запасом» для предупреждения, НЕ фактическая потребность в
/// физической памяти (G6.9: phys_footprint ≈0.37–0.43 ГиБ на Pocket).
pub const RAM_PER_POCKET_FP32_MB: u64 = 1100;
/// То же для INT8-графов (main/flow/decoder квантованные).
pub const RAM_PER_POCKET_INT8_MB: u64 = 700;
/// Резерв в оценке потребности для GUI, ОС и сопутствующих операций
/// (ffmpeg-энкодер, буферы), МиБ. Приблизительный ориентир (значение
/// существовавшего механизма ram_limit_workers, G6.6), не доказательство
/// покрытия ошибки оценки.
pub const RAM_RESERVE_MB: u64 = 1500;

/// Ориентир RAM одного Pocket по точности графов, МиБ (единый источник для
/// GUI, настроек и конвейера).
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
    /// Эвристическая оценка доступной памяти, МиБ (None — системный API не
    /// ответил, доступная память НЕИЗВЕСТНА; никакого fallback-числа вместо
    /// замера — вызывающий код честно сообщает «неизвестно»). Это
    /// ЭВРИСТИКА (см. `estimate_available_mb_pure`), не гарантия и не
    /// условие запуска.
    pub available_ram_mb: Option<u64>,
    /// `free_count` НА МОМЕНТ ЗАМЕРА, МиБ — только диагностика «сколько
    /// было свободно тогда»; НЕ обещание будущего выделения. None — замер
    /// не выполнялся (подставные caps/отказ API).
    pub free_at_measurement_mb: Option<u64>,
    /// Давление памяти ОС (`kern.memorystatus_vm_pressure_level`) на момент
    /// замера; `Unknown` — API не ответил (для подставных caps задаётся
    /// явно через `with_pressure`).
    pub pressure: MemoryPressure,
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

    /// Production: статические поля из кэша, RAM/давление — из кэша (TTL)
    /// или свежий замер. Никаких внешних подмен оценки: пользовательский
    /// запуск видит только реальные системные API (диагностическое
    /// переопределение `SHTORM_GUI_RAM_ASSUME_MB` удалено вместе с жёстким
    /// допуском — synthetic caps существуют только в тестах).
    #[cfg(not(test))]
    fn detect_inner(fresh: bool) -> Self {
        let (available, free_at_measurement, pressure) = available_ram_mb_cached(fresh);
        Self {
            logical_cpus: logical_cpus(),
            total_ram_mb: total_ram_mb(),
            available_ram_mb: available,
            free_at_measurement_mb: free_at_measurement,
            pressure,
        }
    }

    /// Тестовая сборка крейта: детерминированные характеристики по
    /// умолчанию (N=8, 16 ГиБ, давление Normal) — production-пути не зависят
    /// от текущей загрузки машины. Сценарии с другой RAM/ядрами/давлением
    /// задаются ЯВНОЙ инъекцией (`with_injected_caps`), а не переменной
    /// окружения: process-global env наблюдали параллельные тесты (R9).
    #[cfg(test)]
    fn detect_inner(fresh: bool) -> Self {
        if let Some(caps) = injected_caps() {
            return caps;
        }
        // Явный тестовый режим РЕАЛЬНЫХ измерений (B2): detect()/detect_fresh()
        // ведут себя как production (кэш TTL / свежий замер). Устанавливается
        // thread-local guard-ом, не process-global env.
        if real_measurement_enabled() {
            let (available, free_at_measurement, pressure) = available_ram_mb_cached(fresh);
            return Self {
                logical_cpus: logical_cpus(),
                total_ram_mb: total_ram_mb(),
                available_ram_mb: available,
                free_at_measurement_mb: free_at_measurement,
                pressure,
            };
        }
        let _ = fresh; // детерминированные значения — кэш не нужен
        Self {
            logical_cpus: TEST_DEFAULT_LOGICAL_CPUS,
            total_ram_mb: Some(TEST_DEFAULT_RAM_MB),
            available_ram_mb: Some(TEST_DEFAULT_RAM_MB),
            // Тестовые константы — не замер: свободная часть неизвестна.
            free_at_measurement_mb: None,
            pressure: MemoryPressure::Normal,
        }
    }

    /// Подставные характеристики для тестов логики (ТЗ §11.1: без
    /// физического доступа к каждому процессору Apple Silicon). Давление
    /// по умолчанию Normal — «здоровая» машина с указанной доступной
    /// памятью; сценарии Warning/Critical задаются `with_pressure`.
    pub fn new(
        logical_cpus: u32,
        total_ram_mb: Option<u64>,
        available_ram_mb: Option<u64>,
    ) -> Self {
        Self {
            logical_cpus,
            total_ram_mb,
            available_ram_mb,
            // Для подставных caps замера не было: свободная часть неизвестна
            // (никаких выдуманных чисел).
            free_at_measurement_mb: None,
            pressure: MemoryPressure::Normal,
        }
    }

    /// Тестовый конструктор: та же машина с указанным давлением памяти ОС.
    pub fn with_pressure(mut self, pressure: MemoryPressure) -> Self {
        self.pressure = pressure;
        self
    }

    /// Жёсткий потолок процессов: P ≤ N (минимум 1, если ядро одно).
    pub fn max_processes(&self) -> u32 {
        self.logical_cpus.max(1)
    }

    /// Жёсткий потолок воркеров при данном P:
    /// W ≤ min(floor(N / P), MAX_IPC_WORKERS); минимум 1. Протокольный
    /// предел входит в ту же формулу, что GUI/валидация/клампы, — GUI не
    /// обещает топологию, которую дочерний процесс отвергнет (R11).
    pub fn max_workers_per_process(&self, processes: u32) -> u32 {
        let p = processes.max(1);
        (self.max_processes() / p)
            .max(1)
            .min(MAX_IPC_WORKERS as u32)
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

// B2: режим РЕАЛЬНЫХ измерений для явно запускаемых real-тестов. Не env:
// thread-local guard, параллельные тесты не затронуты.
#[cfg(test)]
thread_local! {
    static REAL_MEASUREMENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn real_measurement_enabled() -> bool {
    REAL_MEASUREMENT.with(|c| c.get())
}

#[cfg(test)]
pub struct RealMeasurementGuard(bool);

#[cfg(test)]
impl Drop for RealMeasurementGuard {
    fn drop(&mut self) {
        REAL_MEASUREMENT.with(|c| c.set(self.0));
    }
}

/// Включить на время (guard) реальные detect()/detect_fresh() в тестовой
/// сборке: каждый вызов измеряет актуальную RAM (detect — с кэшем TTL,
/// detect_fresh — без кэша), как в production. Вложенные guard-ы
/// восстанавливают предыдущее состояние.
#[cfg(test)]
pub fn with_real_measurement() -> RealMeasurementGuard {
    let previous = REAL_MEASUREMENT.with(|c| c.replace(true));
    RealMeasurementGuard(previous)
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
    /// `active_count` — очередь active (для нижней границы пересечения).
    pub active_pages: u64,
    /// `wire_count` — wired-страницы (для нижней границы пересечения).
    pub wire_pages: u64,
    /// `external_page_count` — все file-backed резидентные страницы
    /// (по всем очередям; XNU). Верхняя граница file-backed части inactive,
    /// НЕ фактическое пересечение (см. `file_inactive_upper_bound_pages`).
    pub external_pages: u64,
    /// `internal_page_count` — anonymous резидентные страницы (все очереди).
    /// Для нижней границы file-backed inactive.
    pub internal_pages: u64,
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

/// ВЕРХНЯЯ граница числа file-backed страниц в очереди inactive:
/// `min(inactive, external)`. Это НЕ фактическое пересечение множеств:
/// при inactive=external=5000 и распределении «все external в active, все
/// inactive anonymous» пересечение равно 0, а верхняя граница — 5000.
pub fn file_inactive_upper_bound_pages(s: &MemorySnapshot) -> u64 {
    s.inactive_pages.min(s.external_pages)
}

/// ДОКАЗУЕМАЯ НИЖНЯЯ граница file-backed inactive — максимум из двух
/// независимых оценок по агрегатам XNU:
/// 1) anonymous inactive ≤ internal (все anonymous-страницы) ⇒
///    file_inactive = inactive − anon_inactive ≥ inactive − internal;
/// 2) file-backed вне inactive ≤ active + wire + speculative ⇒
///    file_inactive ≥ external − (active + wire + speculative).
///
/// На реальной загруженной машине граница часто равна 0 (anonymous
/// доминируют) — поэтому как оценка ДОСТУПНОГО она не используется:
/// такая оценка была бы бесполезно низкой. Она документирует предел знания
/// и проверяется тестами (эвристика не выдаётся за нижнюю границу).
pub fn file_inactive_lower_bound_pages(s: &MemorySnapshot) -> u64 {
    let by_internal = s.inactive_pages.saturating_sub(s.internal_pages);
    let non_inactive = s
        .active_pages
        .saturating_add(s.wire_pages)
        .saturating_add(s.speculative_pages);
    let by_external = s.external_pages.saturating_sub(non_inactive);
    by_internal.max(by_external)
}

/// Доля ВЕРХНЕЙ границы file-backed inactive, принимаемая за доступную
/// (оценка v4, калибровка G6.9): Normal — целиком (U), Warning — U/4,
/// Critical/Unknown — 0. Это ограниченная эвристика для ДИАГНОСТИЧЕСКОЙ
/// оценки: истинное пересечение неизвестно и лежит в [lower, upper];
/// максимальная ошибка (переоценка) равна самому кредиту. Резерв 1500 МиБ
/// НЕ является доказательством покрытия этой ошибки. На оценку больше нет
/// завязано никакого запрета запуска (RAM ADVISORY HOTFIX).
fn file_inactive_credit_pages(s: &MemorySnapshot) -> u64 {
    let divisor = match s.pressure {
        MemoryPressure::Normal => 1,
        MemoryPressure::Warning => 4,
        MemoryPressure::Critical | MemoryPressure::Unknown => return 0,
    };
    file_inactive_upper_bound_pages(s) / divisor
}

/// Эвристическая оценка доступной RAM (R2/R3, B1; v4 — G6.9):
/// 1) `free_count` — свободные страницы НА МОМЕНТ ЗАМЕРА (speculative уже
///    входит в free_count — SDK mach/vm_statistics.h); это не обещание
///    будущего выделения;
/// 2) file-backed inactive — доля верхней границы
///    `U = min(inactive, external)`: U при Normal, U/4 при Warning;
///    распределение очередей по типам страниц SDK/XNU не отдаёт, поэтому
///    это эвристика с явной границей ошибки (не хуже кредита), а не
///    фактическое пересечение; dirty file-backed могут требовать writeback;
/// 3) anonymous inactive НЕ кредитуется: swap — не свободная физическая
///    RAM; выгрузка требует I/O и времени, а свободный swap ничего не
///    говорит об устойчивой пропускной способности. `vm.swapusage`
///    снимается ТОЛЬКО для диагностики (в сумме и guard-е не участвует);
/// 4) `purgeable_count` не добавляется (резидентные страницы уже в
///    active/inactive — прежняя формула считала их дважды, R2);
/// 5) давление: Normal — кредит U целиком (U — верхняя граница, не
///    гарантия); Warning — U/4; Critical/Unknown — только free; оценка
///    ограничена физическим total RAM (cap_available_mb);
/// 6) speculative не складывается; compressor не считается доступным.
///
/// Известное ограничение (причина RAM ADVISORY HOTFIX): при обычной фоновой
/// нагрузке macOS держит `free` около нуля, а U ограничен числом
/// file-backed страниц (страницы anonymous в компрессоре не кредитуются),
/// поэтому оценка систематически НИЖЕ памяти, реально доступной новому
/// процессу. Оценка — приблизительный ориентир для предупреждения и
/// сравнения, не измерение «помещается/не помещается».
pub fn estimate_available_mb_pure(s: &MemorySnapshot) -> u64 {
    let to_mb = |pages: u64| pages.saturating_mul(s.page_size) / (1024 * 1024);
    let free = to_mb(s.free_pages);
    free.saturating_add(to_mb(file_inactive_credit_pages(s)))
}

/// Ограничить оценку физическим объёмом установленной RAM (v4): оценка
/// не может превышать total; None — ограничение невозможно/неизвестно.
pub fn cap_available_mb(available: u64, total: Option<u64>) -> u64 {
    match total {
        Some(t) => available.min(t),
        None => available,
    }
}

/// `free_count` на момент замера, МиБ — только диагностика (не обещание
/// будущего выделения).
pub fn free_at_measurement_mb(s: &MemorySnapshot) -> u64 {
    s.free_pages
        .saturating_mul(s.page_size)
        .saturating_div(1024 * 1024)
}

/// Тройка свежих данных о RAM (без кэша): (эвристическая оценка доступной,
/// `free_count` на момент замера, давление памяти). Все — из ОДНОГО снимка.
#[cfg(target_os = "macos")]
fn measure_memory_mb() -> (Option<u64>, Option<u64>, MemoryPressure) {
    match memory_snapshot() {
        Some(s) => (
            Some(cap_available_mb(
                estimate_available_mb_pure(&s),
                total_ram_mb(),
            )),
            Some(free_at_measurement_mb(&s)),
            s.pressure,
        ),
        None => (None, None, MemoryPressure::Unknown),
    }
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
        active_pages: stats.active_count as u64,
        wire_pages: stats.wire_count as u64,
        external_pages: stats.external_page_count as u64,
        internal_pages: stats.internal_page_count as u64,
        purgeable_pages: stats.purgeable_count as u64,
        speculative_pages: stats.speculative_count as u64,
        compressor_pages: stats.compressor_page_count as u64,
        pressure,
        swap_total_mb,
        swap_avail_mb,
    })
}

/// `kern.memorystatus_vm_pressure_level` → давление; ошибка API — None
/// (модель трактует неизвестное давление как Unknown: только free).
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
/// `fresh` — принудительное измерение перед запуском задания (B2: real-тесты
/// используют этот же путь через `with_real_measurement`, поэтому снимок
/// НЕ замораживается на весь цикл — detect_fresh всегда измеряет заново).
fn available_ram_mb_cached(fresh: bool) -> (Option<u64>, Option<u64>, MemoryPressure) {
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    const TTL: Duration = Duration::from_millis(1500);
    type RamSample = (Option<u64>, Option<u64>, MemoryPressure);
    type RamCache = Mutex<Option<(Instant, RamSample)>>;
    static CACHE: OnceLock<RamCache> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if !fresh {
        if let Ok(g) = cache.lock() {
            if let Some((at, sample)) = *g {
                if at.elapsed() < TTL {
                    return sample;
                }
            }
        }
    }
    let measured = measure_memory_mb();
    if let Ok(mut g) = cache.lock() {
        *g = Some((Instant::now(), measured));
    }
    measured
}

/// Полный объём физической памяти, МиБ (Windows — GlobalMemoryStatusEx).
#[cfg(windows)]
fn total_ram_mb() -> Option<u64> {
    static CACHE: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *CACHE.get_or_init(|| global_memory_status().map(|st| st.ullTotalPhys / (1024 * 1024)))
}

/// Данные о RAM (Windows — ullAvailPhys; прежний механизм G6.6 сохранён:
/// это уже системная оценка доступного). Отдельного «free-only» счётчика
/// Windows не даёт — свободная часть равна той же оценке; уровня давления
/// в этом API нет.
#[cfg(windows)]
fn measure_memory_mb() -> (Option<u64>, Option<u64>, MemoryPressure) {
    let available = global_memory_status().map(|st| {
        cap_available_mb(
            st.ullAvailPhys / (1024 * 1024),
            Some(st.ullTotalPhys / (1024 * 1024)),
        )
    });
    (available, available, MemoryPressure::Unknown)
}

#[cfg(windows)]
fn global_memory_status() -> Option<windows_sys::Win32::System::SystemInformation::MEMORYSTATUSEX> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut st: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    st.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    (unsafe { GlobalMemoryStatusEx(&mut st) } != 0).then_some(st)
}

/// Нераспознанная платформа: объём и доступная память неизвестны —
/// вызывающий код сообщает «неизвестно» (никаких выдуманных чисел).
#[cfg(not(any(target_os = "macos", windows)))]
fn total_ram_mb() -> Option<u64> {
    None
}

#[cfg(not(any(target_os = "macos", windows)))]
fn measure_memory_mb() -> (Option<u64>, Option<u64>, MemoryPressure) {
    (None, None, MemoryPressure::Unknown)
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
// 4. Оценка RAM и предупреждение (advisory)
// ============================================================================

/// Оценка потребности конфигурации в RAM БЕЗ резерва, МиБ: столько
/// «займут» Pocket, которые реально будут загружены (P=1 → min(W, C);
/// P>1 → все P×W — существующая семантика загрузки), по приблизительному
/// ориентиру на один Pocket выбранной точности. Накладные расходы
/// процессов/IPC отдельным членом не нужны: ориентир на Pocket (1100/700)
/// получен на P1W1 (весь процесс целиком) и с запасом покрывает W>1 и P>1
/// (M1: P2W2 RSS 3717 МБ ≤ 4×1100).
pub fn estimate_ram_required_mb(cfg: &ParallelSettings, precision: ModelPrecision) -> u64 {
    let pockets = cfg.planned_pockets() as u64;
    pockets.saturating_mul(ram_per_pocket_mb(precision))
}

/// Ориентировочная оценка RAM конфигурации — ДИАГНОСТИКА и основа
/// предупреждения, а не условие запуска (RAM ADVISORY HOTFIX, PR №3).
/// Сравниваются две приблизительные величины: «потребность с запасом»
/// (загружаемые Pocket × ориентир + резерв) и эвристическая оценка
/// доступной памяти. Ни одна из них не является фактической потребностью в
/// физической памяти или обещанием выделения; результат никогда не
/// запрещает запуск и не подменяет настройки.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RamAssessment {
    /// Оценка потребности с запасом, МиБ (загружаемые Pocket × ориентир
    /// точности + резерв).
    pub required_mb: u64,
    /// Эвристическая оценка доступной RAM, МиБ; None — системный API не
    /// ответил, доступная память НЕИЗВЕСТНА (fallback-число не подставляется).
    pub available_mb: Option<u64>,
    /// `free_count` на момент замера, МиБ — диагностика; None — замера не было.
    pub free_at_measurement_mb: Option<u64>,
    /// Давление памяти ОС на момент замера.
    pub pressure: MemoryPressure,
    /// Оценка потребности с запасом не превышает оценку доступной (обе
    /// известны). При неизвестной доступной памяти — false: оценить нельзя.
    pub fits_estimate: bool,
}

/// Оценить RAM конфигурации на заданных характеристиках (чистая функция).
pub fn assess_ram(
    cfg: &ParallelSettings,
    caps: &HardwareCapabilities,
    precision: ModelPrecision,
) -> RamAssessment {
    let required = estimate_ram_required_mb(cfg, precision).saturating_add(RAM_RESERVE_MB);
    // free-часть — только диагностика и не превышает оценку доступной.
    let available = caps.available_ram_mb;
    RamAssessment {
        required_mb: required,
        available_mb: available,
        free_at_measurement_mb: caps
            .free_at_measurement_mb
            .zip(available)
            .map(|(free, v)| free.min(v)),
        pressure: caps.pressure,
        fits_estimate: available.is_some_and(|v| v >= required),
    }
}

/// Уровень предупреждения о RAM. Никогда не запрещает запуск валидного
/// задания: пользователь видит риск и сам нажимает «Запустить».
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RamAdvisoryLevel {
    /// Оснований для предупреждения нет: оценка потребности вписывается в
    /// оценку доступной, давление Normal (или не измерено).
    None,
    /// Возможна нехватка памяти: вероятны замедление и подкачка (swap),
    /// возможны сбои выделения памяти; либо оценка потребности превышает
    /// оценку доступной, либо доступная неизвестна, либо система сообщает
    /// о давлении (warning).
    Warning,
    /// Система сообщает о КРИТИЧЕСКОМ давлении памяти — заметное
    /// предупреждение до запуска; высокий риск замедления, swap и
    /// аварийного завершения.
    Critical,
}

/// Предупреждение о RAM до запуска (advisory).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RamAdvisory {
    pub level: RamAdvisoryLevel,
    /// Короткая русская диагностика с обеими оценками и явным заявлением,
    /// что запуск не запрещён.
    pub message: String,
}

impl MemoryPressure {
    /// Краткая подпись давления для диагностики.
    pub fn label(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Warning => "warning",
            Self::Critical => "critical",
            Self::Unknown => "неизвестно",
        }
    }
}

impl RamAssessment {
    /// Уровень предупреждения по оценке и давлению:
    /// Critical — давление критическое; Warning — давление warning, оценка
    /// потребности превышает оценку доступной или доступная неизвестна;
    /// None — оценка вписывается и давление не warning.
    pub fn advisory_level(&self) -> RamAdvisoryLevel {
        match self.pressure {
            MemoryPressure::Critical => RamAdvisoryLevel::Critical,
            MemoryPressure::Warning => RamAdvisoryLevel::Warning,
            MemoryPressure::Normal | MemoryPressure::Unknown => {
                if self.fits_estimate {
                    RamAdvisoryLevel::None
                } else {
                    RamAdvisoryLevel::Warning
                }
            }
        }
    }

    /// Предупреждение (`None` — оснований нет). Не запрещает запуск.
    pub fn advisory(&self) -> Option<RamAdvisory> {
        let level = self.advisory_level();
        if level == RamAdvisoryLevel::None {
            return None;
        }
        let estimates = match self.available_mb {
            Some(avail) => format!(
                "Оценка потребности с запасом: {}; оценка доступной: {}; возможна нехватка \
                 памяти — вероятны замедление и подкачка (swap), возможны сбои выделения \
                 памяти; синтез будет запущен с выбранными параметрами",
                format_gb(self.required_mb),
                format_gb(avail)
            ),
            None => format!(
                "Оценка потребности с запасом: {}; оценка доступной памяти неизвестна \
                 (системный API не ответил); возможна нехватка памяти — вероятны \
                 замедление и подкачка (swap), возможны сбои выделения памяти; синтез будет \
                 запущен с выбранными параметрами",
                format_gb(self.required_mb)
            ),
        };
        let message = match level {
            RamAdvisoryLevel::Critical => format!(
                "Внимание — критическая нехватка оперативной памяти (сообщение системы): \
                 высокий риск сильного замедления, подкачки (swap) и аварийного завершения. \
                 {estimates}"
            ),
            RamAdvisoryLevel::Warning if self.pressure == MemoryPressure::Warning => {
                format!("Давление памяти: система сообщает о нехватке (warning). {estimates}")
            }
            RamAdvisoryLevel::Warning => estimates,
            RamAdvisoryLevel::None => unreachable!("обработано выше"),
        };
        Some(RamAdvisory { level, message })
    }

    /// Компактная строка обеих оценок для краткого предупреждения в GUI
    /// (однострочный бейдж у кнопки запуска; полный текст — `advisory`).
    pub fn compact_line(&self) -> String {
        match self.available_mb {
            Some(avail) => format!(
                "оценка потребности с запасом {} · доступной {}",
                format_gb(self.required_mb),
                format_gb(avail)
            ),
            None => format!(
                "оценка потребности с запасом {} · доступная память неизвестна",
                format_gb(self.required_mb)
            ),
        }
    }

    /// Строка для информационной строки GUI и журнала запуска: обе оценки
    /// названы оценками; при отсутствии замера доступная память честно
    /// называется неизвестной (никакого числа вместо замера).
    pub fn short_line(&self) -> String {
        let required = format_gb(self.required_mb);
        match (self.available_mb, self.free_at_measurement_mb) {
            (Some(avail), Some(free)) => format!(
                "RAM ≈ {} (оценка доступной; свободно на момент замера {}) · потребность с \
                 запасом ≈ {required}",
                format_gb(avail),
                format_gb(free)
            ),
            (Some(avail), None) => format!(
                "RAM ≈ {} (оценка доступной) · потребность с запасом ≈ {required}",
                format_gb(avail)
            ),
            (None, _) => format!(
                "RAM: доступная память неизвестна (системный API не ответил) · потребность с \
                 запасом ≈ {required}"
            ),
        }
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
/// бюджет и оценка RAM (диагностика/предупреждение). Одна и та же структура
/// используется блоком GUI и запуском одиночного/пакетного синтеза.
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
    /// Оценка RAM — приблизительные ориентиры и предупреждение (advisory),
    /// НЕ условие запуска.
    pub ram: RamAssessment,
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
        ram: assess_ram(cfg, caps, precision),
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

    /// R11: протокольный предел Init согласован с моделью ограничений —
    /// GUI/клампы не предлагают W, который дочерний процесс отвергнет.
    #[test]
    fn protocol_worker_limit_is_consistent_with_validation() {
        assert_eq!(
            MAX_IPC_WORKERS,
            crate::hybrid::MAX_IPC_WORKERS,
            "единый протокольный предел в hwlimits и hybrid"
        );
        let huge = HardwareCapabilities::new(1024, Some(1024 * 1024), Some(1024 * 1024));
        assert_eq!(huge.max_workers_per_process(1), 256);
        assert_eq!(combo_ranges(&ps(1, 1, 1, 1), &huge).max_workers, 256);
        let mut cfg = ps(1, 300, 300, 1);
        assert!(!is_within_cpu_limits(&cfg, &huge), "W=300 > 256 отвергнут");
        assert!(clamp_to_hardware(&mut cfg, &huge));
        assert_eq!(
            cfg.workers_per_process, 256,
            "кламп до протокольного предела"
        );
        assert!(is_within_cpu_limits(&cfg, &huge));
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
        // INT8 легче ровно на ориентир точности
        assert_eq!(estimate_ram_required_mb(&ps(2, 4, 2, 4), INT8), 8 * 700);
        // резерв входит в оценку потребности с запасом
        let asm = assess_ram(&ps(2, 4, 2, 4), &m8, FP32);
        assert_eq!(asm.required_mb, 8 * 1100 + RAM_RESERVE_MB);
        assert!(asm.fits_estimate && asm.available_mb.is_some());
        assert_eq!(asm.advisory_level(), RamAdvisoryLevel::None);
    }

    /// Матрица ТЗ §11.1: CPU/RAM × FP32/INT8 — арифметика оценки
    /// потребности с запасом (fits_estimate) на разных машинах.
    #[test]
    fn ram_estimate_matrix() {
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
            // доступно вся установленная; проверяем максимальные конфигурации
            let big = HardwareCapabilities::new(n, Some(total), Some(total));
            for precision in [FP32, INT8] {
                // максимум Pocket = N; C=T=1 — минимальный бюджет
                let max_cfg = ps(n, 1, n, 1);
                let mut clamped = max_cfg;
                clamp_to_hardware(&mut clamped, &big);
                assert!(is_within_cpu_limits(&clamped, &big));
                let asm = assess_ram(&clamped, &big, precision);
                let per = ram_per_pocket_mb(precision);
                assert_eq!(asm.required_mb, n as u64 * per + RAM_RESERVE_MB);
                let expect_fits = total >= n as u64 * per + RAM_RESERVE_MB;
                assert_eq!(
                    asm.fits_estimate, expect_fits,
                    "N={n} RAM={ram_gb}ГБ {precision:?}"
                );
                // допустим и симметричный однопроцессный вариант
                let one = ps(1, n, n, 1);
                let mut cl = one;
                clamp_to_hardware(&mut cl, &big);
                assert!(is_within_cpu_limits(&cl, &big));
                assert_eq!(cl.planned_pockets(), n);
            }
        }
        // 8 ГБ FP32 на максимуме (8 Pocket): 8×1100+1500=10300 > 8192
        let m = caps(8, 8 * 1024, 8 * 1024);
        let mut cfg = ps(8, 1, 8, 1);
        clamp_to_hardware(&mut cfg, &m);
        let asm = assess_ram(&cfg, &m, FP32);
        assert!(!asm.fits_estimate, "8×FP32 + резерв > 8 ГБ");
        assert_eq!(asm.required_mb, 10_300);
        // …но INT8: 8×700+1500=7100 ≤ 8192
        assert!(assess_ram(&cfg, &m, INT8).fits_estimate);
        // …и FP32 с 5 Pocket: 5×1100+1500=7000 ≤ 8192
        let mut smaller = ps(5, 1, 5, 1);
        clamp_to_hardware(&mut smaller, &m);
        assert!(assess_ram(&smaller, &m, FP32).fits_estimate);
    }

    /// ТЗ §11.3: оценка сравнивается с ДОСТУПНОЙ, а не установленной;
    /// влияние резерва; граница required == available.
    #[test]
    fn ram_estimate_uses_available_not_total_and_reserve_effect() {
        // 16 ГБ установлено, оценка доступной 4 ГБ: 4 Pocket FP32 (5900) выше
        let busy = caps(8, 16 * 1024, 4 * 1024);
        let cfg = ps(2, 2, 4, 2); // 4×1100=4400, с резервом 5900 > 4096
        assert!(!assess_ram(&cfg, &busy, FP32).fits_estimate);
        // 2 Pocket (2200+1500=3700 ≤ 4096) — вписывается
        assert!(assess_ram(&ps(1, 2, 2, 2), &busy, FP32).fits_estimate);
        // без резерва 4400 МиБ > 4096 МиБ всё равно выше: в этом сценарии
        // превышение не «из-за резерва», а из-за самих Pocket
        // точно на границе: required == available → вписывается (≥)
        let edge = caps(8, 16 * 1024, 2 * 1100 + RAM_RESERVE_MB);
        assert!(assess_ram(&ps(1, 2, 2, 2), &edge, FP32).fits_estimate);
        let below = caps(8, 16 * 1024, 2 * 1100 + RAM_RESERVE_MB - 1);
        assert!(!assess_ram(&ps(1, 2, 2, 2), &below, FP32).fits_estimate);
    }

    /// Неизвестная доступная RAM (системный API не ответил): честное
    /// «неизвестно» — никакого fallback-числа вместо замера, оценка
    /// вписываемости невозможна, предупреждение обязательно.
    #[test]
    fn ram_unknown_is_reported_honestly() {
        let unknown = HardwareCapabilities::new(8, Some(16 * 1024), None);
        let asm = assess_ram(&ps(1, 2, 2, 4), &unknown, FP32);
        assert_eq!(asm.available_mb, None, "fallback не выдаётся за замер");
        assert!(
            !asm.fits_estimate,
            "при неизвестной доступной оценить нельзя"
        );
        assert_eq!(asm.free_at_measurement_mb, None, "замера не было");
        assert_eq!(asm.required_mb, 2 * 1100 + RAM_RESERVE_MB);
        let line = asm.short_line();
        assert!(line.contains("неизвестна"), "{line}");
        assert!(line.contains("потребность с запасом"), "{line}");
        assert!(!line.contains("свободно на момент замера"), "{line}");
        assert!(
            !line.contains("≈ 4.0 ГБ"),
            "никакого выдуманного числа: {line}"
        );
        let adv = asm
            .advisory()
            .expect("неизвестная доступная — предупреждение");
        assert_eq!(adv.level, RamAdvisoryLevel::Warning);
        assert!(adv.message.contains("неизвестна"), "{}", adv.message);
        assert!(
            adv.message
                .contains("синтез будет запущен с выбранными параметрами"),
            "{}",
            adv.message
        );
        // неизвестно всё (объём и доступная) — то же честное «неизвестно»
        let nothing = HardwareCapabilities::new(8, None, None);
        let asm = assess_ram(&ps(1, 4, 4, 4), &nothing, FP32);
        assert_eq!(asm.available_mb, None);
        assert!(!asm.fits_estimate);
        assert_eq!(asm.advisory().unwrap().level, RamAdvisoryLevel::Warning);
    }

    // ===== RAM ADVISORY HOTFIX (PR №3): оценка RAM — не условие запуска =====

    /// Synthetic caps 8CPU/16GiB; оценка доступной 2381 / 2867 / 0 МиБ и
    /// неизвестная; давление Normal/Warning/Critical/Unknown. Валидные
    /// P1W1C1T2 и P2W1C2T2 (FP32 и INT8): `fits_estimate` — только
    /// арифметика оценок, результат НИКОГДА не является запретом; вместо
    /// отказа — предупреждение с явным «синтез будет запущен с выбранными
    /// параметрами».
    #[test]
    fn ramh_assessment_is_advisory_never_a_gate() {
        let total = Some(16 * 1024);
        let pressures = [
            MemoryPressure::Normal,
            MemoryPressure::Warning,
            MemoryPressure::Critical,
            MemoryPressure::Unknown,
        ];
        for avail in [Some(2381u64), Some(2867), Some(0), None] {
            for pressure in pressures {
                let caps = HardwareCapabilities::new(8, total, avail).with_pressure(pressure);
                for (cfg, precision) in [
                    (ps(1, 1, 1, 2), FP32),
                    (ps(2, 1, 2, 2), FP32),
                    (ps(1, 1, 1, 2), INT8),
                    (ps(2, 1, 2, 2), INT8),
                ] {
                    // структурные инварианты не зависят от RAM
                    assert!(is_within_cpu_limits(&cfg, &caps));
                    let asm = assess_ram(&cfg, &caps, precision);
                    let per = ram_per_pocket_mb(precision);
                    let pockets = cfg.planned_pockets() as u64;
                    assert_eq!(asm.required_mb, pockets * per + RAM_RESERVE_MB);
                    assert_eq!(
                        asm.fits_estimate,
                        avail.is_some_and(|a| a >= asm.required_mb),
                        "available={avail:?} {pressure:?} {cfg:?} {precision:?}"
                    );
                    assert_eq!(asm.available_mb, avail, "оценка не подменяется");
                    assert_eq!(asm.pressure, pressure);
                    let adv = asm.advisory();
                    let label = format!("available={avail:?} {pressure:?} {cfg:?} {precision:?}: ");
                    match pressure {
                        MemoryPressure::Critical => {
                            let adv = adv.as_ref().expect("Critical — всегда предупреждение");
                            assert_eq!(adv.level, RamAdvisoryLevel::Critical, "{label}");
                            assert!(
                                adv.message.contains("критическая нехватка"),
                                "{label}{}",
                                adv.message
                            );
                        }
                        MemoryPressure::Warning => {
                            // warning-давление — предупреждение даже при
                            // вписывающейся оценке
                            let adv = adv.as_ref().expect("warning — предупреждение");
                            assert_eq!(adv.level, RamAdvisoryLevel::Warning, "{label}");
                        }
                        _ if asm.fits_estimate => {
                            assert!(
                                adv.is_none(),
                                "{label}оценка вписывается — предупреждения нет: {:?}",
                                adv.as_ref().map(|a| a.message.as_str())
                            );
                        }
                        _ => {
                            let adv = adv
                                .as_ref()
                                .expect("оценка не вписывается — предупреждение");
                            assert_eq!(adv.level, RamAdvisoryLevel::Warning, "{label}");
                        }
                    }
                    if let Some(adv) = adv.as_ref() {
                        assert!(
                            adv.message
                                .contains("синтез будет запущен с выбранными параметрами"),
                            "{label}{}",
                            adv.message
                        );
                        for banned in [
                            "Недостаточно",
                            "недоступен",
                            "не помещается",
                            "запрещ",
                            "отмен",
                        ] {
                            assert!(
                                !adv.message.contains(banned),
                                "{label}«{banned}» недопустимо: {}",
                                adv.message
                            );
                        }
                        if avail.is_some() {
                            assert!(
                                adv.message.contains(&format!(
                                    "Оценка потребности с запасом: {}; оценка доступной: {};",
                                    format_gb(asm.required_mb),
                                    format_gb(avail.unwrap())
                                )),
                                "{label}{}",
                                adv.message
                            );
                        } else {
                            assert!(
                                adv.message.contains(
                                    "оценка доступной памяти неизвестна (системный API не ответил)"
                                ),
                                "{label}{}",
                                adv.message
                            );
                        }
                    }
                    // free-часть — только диагностика и не выше оценки
                    if let (Some(free), Some(a)) = (asm.free_at_measurement_mb, asm.available_mb) {
                        assert!(free <= a);
                    }
                }
            }
        }
        // Реальная жалоба v1.2 (скриншот): Fast FP32 Optimal, оценка
        // доступной 2381 МиБ, потребность 2600 МиБ — предупреждение, не отказ.
        let owner = caps(8, 16 * 1024, 2381);
        let asm = assess_ram(&ps(1, 1, 1, 2), &owner, FP32);
        assert_eq!(asm.required_mb, 2600);
        assert!(!asm.fits_estimate);
        let adv = asm.advisory().unwrap();
        assert_eq!(adv.level, RamAdvisoryLevel::Warning);
        assert_eq!(
            adv.message,
            "Оценка потребности с запасом: 2.5 ГБ; оценка доступной: 2.3 ГБ; возможна \
             нехватка памяти — вероятны замедление и подкачка (swap), возможны сбои \
             выделения памяти; синтез будет запущен с выбранными параметрами"
        );
        // free на момент замера показывается отдельно и называется замером
        let mut measured = owner;
        measured.free_at_measurement_mb = Some(400);
        let line = assess_ram(&ps(1, 1, 1, 2), &measured, FP32).short_line();
        assert!(
            line.contains("свободно на момент замера 0.4 ГБ"),
            "«{}»",
            line
        );
        assert!(line.contains("RAM ≈ 2.3 ГБ (оценка доступной"), "{line}");
        assert!(line.contains("потребность с запасом ≈ 2.5 ГБ"), "{line}");
        assert!(
            !line.contains("требуется"),
            "оценка не называется требованием: {line}"
        );
    }

    /// free_count на момент замера не выше оценки доступной (диагностика).
    #[test]
    fn ramh_free_at_measurement_is_clamped_to_estimate() {
        let mut caps = HardwareCapabilities::new(8, Some(16 * 1024), Some(3000));
        caps.free_at_measurement_mb = Some(5000);
        assert_eq!(
            assess_ram(&ps(1, 1, 1, 2), &caps, FP32).free_at_measurement_mb,
            Some(3000)
        );
        // неизвестная доступная — свободная часть тоже неизвестна
        let mut unknown = HardwareCapabilities::new(8, Some(16 * 1024), None);
        unknown.free_at_measurement_mb = Some(100);
        assert_eq!(
            assess_ram(&ps(1, 1, 1, 2), &unknown, FP32).free_at_measurement_mb,
            None
        );
    }

    // ===== R2/R3/B1: чистая модель доступной RAM (инъекционные данные) =====

    const PAGE: u64 = 16 * 1024;
    fn snap(free: u64, inactive: u64, external: u64, purgeable: u64) -> MemorySnapshot {
        MemorySnapshot {
            page_size: PAGE,
            free_pages: free,
            inactive_pages: inactive,
            active_pages: 0,
            wire_pages: 0,
            external_pages: external,
            internal_pages: 0,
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
        // v4 Normal: free + U, U = min(inactive=2000, external=3000)
        assert_eq!(estimate_available_mb_pure(&a), mb(1000) + mb(2000));
    }

    /// B1: одинаковая агрегатная картина может скрывать РАЗНОЕ
    /// распределение страниц. Верхняя граница пересечения не равна
    /// фактическому пересечению; нижняя граница может быть 0. Модель
    /// кредитует долю верхней границы (эвристика), и её максимальная
    /// ошибка равна кредиту — это зафиксировано в документации.
    #[test]
    fn heuristic_bounds_and_distribution_counterexample() {
        // inactive=5000, external=5000; все external могут быть в active,
        // а все inactive — anonymous (internal=5000): пересечение = 0.
        let mut s = snap(1000, 5000, 5000, 0);
        s.internal_pages = 5000; // все inactive могут быть anonymous
        s.active_pages = 5000; // и все external — в active
        assert_eq!(
            file_inactive_lower_bound_pages(&s),
            0,
            "доказуемая нижняя граница пересечения — 0"
        );
        assert_eq!(
            file_inactive_upper_bound_pages(&s),
            5000,
            "верхняя граница — min(inactive, external)"
        );
        assert!(file_inactive_lower_bound_pages(&s) <= file_inactive_upper_bound_pages(&s));
        // v4 Normal: кредит = U целиком, НЕ доказанное пересечение
        assert_eq!(estimate_available_mb_pure(&s), mb(1000) + mb(5000));
        // Максимальная переоценка эвристики = кредит (5000 страниц)
        let max_overestimate_pages = file_inactive_upper_bound_pages(&s);
        assert_eq!(max_overestimate_pages, 5000);
        // Другая (невидимая счётчикам) раскладка тех же агрегатов:
        // четыре разных распределения дают ОДИН результат — модель
        // сознательно distribution-blind.
        let mut s2 = snap(1000, 5000, 5000, 0);
        s2.internal_pages = 0; // все inactive могут быть file-backed
        s2.active_pages = 5000;
        s2.wire_pages = 0;
        assert_eq!(estimate_available_mb_pure(&s2), mb(1000) + mb(5000));
        // Вторая нижняя граница: external вне inactive ограничен
        // active+wire+speculative → file_inactive ≥ external − non_inactive
        let mut s3 = snap(1000, 5000, 5000, 0);
        s3.internal_pages = 10000; // первая граница = 0
        s3.active_pages = 1000;
        s3.wire_pages = 500;
        assert_eq!(
            file_inactive_lower_bound_pages(&s3),
            3500,
            "external − (active+wire+spec) = 5000−1500"
        );
        assert!(file_inactive_lower_bound_pages(&s3) <= file_inactive_upper_bound_pages(&s3));
    }

    /// R3/B1/v4: давление и swap. Кредит — U (Normal), U/4 (Warning),
    /// 0 (Critical/Unknown). Swap в сумму НЕ входит: свободный swap — не
    /// свободная физическая RAM; выгрузка требует I/O. Поля swap снимаются
    /// для диагностики и не меняют оценку.
    #[test]
    fn available_model_pressure_and_swap_policy() {
        let base = snap(1000, 5000, 2000, 0);
        assert_eq!(
            estimate_available_mb_pure(&base),
            mb(1000) + mb(2000),
            "v4 Normal: free + min(5000,2000)"
        );
        let mut warning = base;
        warning.pressure = MemoryPressure::Warning;
        assert_eq!(
            estimate_available_mb_pure(&warning),
            mb(1000) + mb(500),
            "Warning: upper/4"
        );
        for pressure in [MemoryPressure::Critical, MemoryPressure::Unknown] {
            let mut s = base;
            s.pressure = pressure;
            assert_eq!(
                estimate_available_mb_pure(&s),
                mb(1000),
                "давление {pressure:?}: только free"
            );
        }
        // swap-поля не участвуют в оценке (ни нулевой, ни исчерпанный, ни
        // свободный swap не меняет результат)
        let mut s = base;
        s.swap_total_mb = 4096;
        s.swap_avail_mb = 0;
        assert_eq!(estimate_available_mb_pure(&s), mb(1000) + mb(2000));
        s.swap_avail_mb = 4096;
        assert_eq!(estimate_available_mb_pure(&s), mb(1000) + mb(2000));
        // гарантированная часть — только free и не зависит от эвристики
        assert_eq!(free_at_measurement_mb(&s), mb(1000));
        assert!(free_at_measurement_mb(&s) <= estimate_available_mb_pure(&s));
    }

    /// G6.9 v4: Normal = free + U, Warning = free + U/4,
    /// Critical/Unknown = free; U=0; cap по total; overflow безопасен.
    #[test]
    fn v4_policy_cap_u_zero_and_overflow() {
        // U=0 (нет inactive/external)
        let zero = snap(1000, 0, 0, 0);
        assert_eq!(estimate_available_mb_pure(&zero), mb(1000));
        // Normal = free + U
        let normal = snap(1000, 4000, 2000, 0);
        assert_eq!(estimate_available_mb_pure(&normal), mb(1000) + mb(2000));
        // Warning = free + U/4
        let mut warning = normal;
        warning.pressure = MemoryPressure::Warning;
        assert_eq!(estimate_available_mb_pure(&warning), mb(1000) + mb(500));
        // Critical/Unknown = free
        for pressure in [MemoryPressure::Critical, MemoryPressure::Unknown] {
            let mut s = normal;
            s.pressure = pressure;
            assert_eq!(estimate_available_mb_pure(&s), mb(1000));
        }
        // cap по физическому total
        assert_eq!(cap_available_mb(20_000, Some(16_384)), 16_384);
        assert_eq!(cap_available_mb(8_000, Some(16_384)), 8_000);
        assert_eq!(cap_available_mb(20_000, None), 20_000);
        // overflow: гигантские счётчики не паникуют, результат насыщается
        let huge = MemorySnapshot {
            page_size: 16 * 1024,
            free_pages: u64::MAX / 2,
            inactive_pages: u64::MAX / 2,
            external_pages: u64::MAX / 2,
            internal_pages: 0,
            active_pages: 0,
            wire_pages: 0,
            purgeable_pages: 0,
            speculative_pages: 0,
            compressor_pages: 0,
            pressure: MemoryPressure::Normal,
            swap_total_mb: 0,
            swap_avail_mb: 0,
        };
        assert!(
            estimate_available_mb_pure(&huge) > 0,
            "насыщение без паники"
        );
        assert_eq!(cap_available_mb(u64::MAX, Some(16_384)), 16_384);
    }

    /// G6.9 v4: сравнение прежней (v3) и текущей (v4) формул ОЦЕНКИ на
    /// реальных снимках сессии. v4 при Normal >= v3, при Warning совпадает.
    /// Это проверка арифметики эвристики: на решение о запуске она больше
    /// не влияет (RAM ADVISORY HOTFIX) — сравниваются числа с прежними
    /// ориентирами потребности, без «допуск/отказ».
    #[test]
    fn v4_vs_v3_on_real_snapshots() {
        // (free_mb, inactive_mb, external_mb, pressure)
        let cases = [
            (1495u64, 4239u64, 3399u64, MemoryPressure::Normal), // idle после reboot
            (1126, 4403, 3277, MemoryPressure::Normal),          // низкое окно
            (2652, 3369, 3277, MemoryPressure::Normal),          // высокое окно
            (605, 3072, 1741, MemoryPressure::Warning),          // warning-окно
        ];
        let fp32_p1w1 = 2600u64;
        let fp32_p1w2 = 3700u64;
        let int8_p1w1 = 2200u64;
        let int8_p1w2 = 2900u64;
        for (free, inactive, external, pressure) in cases {
            let u = inactive.min(external);
            let (v3, v4) = match pressure {
                MemoryPressure::Normal => (free + u / 2, free + u),
                MemoryPressure::Warning => (free + u / 4, free + u / 4),
                _ => (free, free),
            };
            assert!(v4 >= v3, "v4 не ниже v3 при {pressure:?}");
            if pressure == MemoryPressure::Normal {
                // низкое окно: v3 ниже потребности P1W2, v4 — выше
                if free == 1126 {
                    assert!(v3 >= fp32_p1w1 && v3 < fp32_p1w2);
                    assert!(v4 >= fp32_p1w2);
                }
                assert!(v4 >= int8_p1w2);
            } else {
                assert!(v4 < fp32_p1w1, "warning-окно: оценка ниже 1 Pocket FP32");
                assert!(v4 < int8_p1w1 || v4 < int8_p1w2);
            }
        }
        // Ориентиры потребности не менялись
        assert_eq!(fp32_p1w1, 2600);
        assert_eq!(int8_p1w2, 2900);
    }

    /// Сообщения: обе величины названы ОЦЕНКАМИ, запуск явно не запрещён;
    /// никаких «Недостаточно / не помещается / профиль недоступен».
    #[test]
    fn ram_messages_name_estimates_honestly() {
        let busy = caps(8, 16 * 1024, 4 * 1024);
        let cfg = ps(2, 2, 4, 2);
        let asm = assess_ram(&cfg, &busy, FP32);
        let adv = asm
            .advisory()
            .expect("оценка не вписывается — предупреждение");
        assert_eq!(adv.level, RamAdvisoryLevel::Warning);
        assert!(
            adv.message.contains("ГБ"),
            "объёмы названы: {}",
            adv.message
        );
        assert!(adv.message.contains("Оценка потребности с запасом"));
        assert!(adv.message.contains("оценка доступной"));
        assert!(
            adv.message
                .contains("синтез будет запущен с выбранными параметрами"),
            "{}",
            adv.message
        );
        for banned in [
            "Недостаточно оперативной памяти",
            "не помещается",
            "недоступен",
            "требуется",
            "Уменьшите",
        ] {
            assert!(!adv.message.contains(banned), "«{banned}»: {}", adv.message);
        }
        let line = asm.short_line();
        assert!(line.contains("оценка доступной"), "{line}");
        // Подставные caps (new) замера не делали: свободная часть НЕ
        // показывается числом — иначе GUI соврал бы про «свободно».
        assert!(!line.contains("свободно на момент замера"), "{line}");
        // Реальный замер: free_count называется «на момент замера», не
        // «гарантированно свободно».
        let mut measured = HardwareCapabilities::new(8, Some(16 * 1024), Some(4 * 1024));
        measured.free_at_measurement_mb = Some(1024);
        let line = assess_ram(&cfg, &measured, FP32).short_line();
        assert!(line.contains("свободно на момент замера 1.0 ГБ"), "{line}");
        assert!(!line.contains("гарантированно"), "{line}");
        // Вписывающаяся оценка при Normal — без предупреждения.
        let ok = assess_ram(&ps(1, 2, 2, 2), &busy, FP32);
        assert!(ok.fits_estimate && ok.advisory().is_none());
        assert!(!ok.short_line().contains("нехватка"), "{}", ok.short_line());
        // Давление warning — предупреждение даже при вписывающейся оценке.
        let warn = assess_ram(
            &ps(1, 2, 2, 2),
            &busy.clone().with_pressure(MemoryPressure::Warning),
            FP32,
        );
        let adv = warn.advisory().expect("warning-давление");
        assert!(adv.message.contains("warning"), "{}", adv.message);
        assert!(adv.message.contains("нехватка памяти"));
        // Critical — заметное предупреждение независимо от оценки.
        let crit = assess_ram(
            &ps(1, 2, 2, 2),
            &busy.clone().with_pressure(MemoryPressure::Critical),
            FP32,
        );
        assert_eq!(crit.advisory_level(), RamAdvisoryLevel::Critical);
        let adv = crit.advisory().unwrap();
        assert!(adv.message.contains("Внимание"), "{}", adv.message);
        assert!(adv.message.contains("критическая нехватка"));
        // Неизвестное давление (API не ответил): решает только оценка.
        let unknown = assess_ram(
            &ps(1, 2, 2, 2),
            &busy.with_pressure(MemoryPressure::Unknown),
            FP32,
        );
        assert!(unknown.fits_estimate && unknown.advisory().is_none());
        assert_eq!(MemoryPressure::Unknown.label(), "неизвестно");
    }

    /// Реальное железо: платформенные функции измерения согласованы
    /// (отдельно от detect(): в юнит-тестах крейта detect() возвращает
    /// детерминированные характеристики — см. TEST_DEFAULT_*).
    #[test]
    #[cfg(target_os = "macos")]
    fn platform_memory_measurement_is_sane() {
        assert!(logical_cpus() >= 1, "N от ОС");
        let total = total_ram_mb().expect("hw.memsize доступен на macOS");
        let (avail, free_at_measurement, pressure) = measure_memory_mb();
        let avail = avail.expect("host_statistics64 доступен");
        let free_at_measurement = free_at_measurement.expect("free_count доступен");
        assert!(avail <= total, "доступная ≤ установленной");
        assert!(
            free_at_measurement <= avail,
            "free на момент замера ≤ оценки"
        );
        assert_ne!(pressure, MemoryPressure::Unknown, "давление читается");
        // Счётчики снимка согласованы; давление и swap читаются.
        let s = memory_snapshot().expect("снимок памяти");
        assert!(
            file_inactive_lower_bound_pages(&s) <= file_inactive_upper_bound_pages(&s),
            "нижняя граница пересечения ≤ верхней"
        );
        assert_eq!(s.page_size as i64, unsafe {
            libc::sysconf(libc::_SC_PAGESIZE)
        });
        assert!(s.free_pages > 0);
        assert!(s.external_pages > 0);
        assert_ne!(s.pressure, MemoryPressure::Unknown, "давление читается");
        // purgeable не влияет на итог (R2) — модель уже проверена above.
        // Не сравниваем с `avail` от ДРУГОГО замера: память между двумя
        // вызовами может измениться (фоновые приложения). Проверяем
        // согласованность чистой оценки с ЭТИМ снимком.
        let est = estimate_available_mb_pure(&s);
        assert!(est <= total, "оценка ≤ установленной RAM");
        let free_mb = s.free_pages.saturating_mul(s.page_size) / (1024 * 1024);
        assert!(est >= free_mb, "оценка не ниже free этого снимка");
        // Production-путь в режиме реальных измерений (thread-local guard):
        // поля caps приходят из реальных API, без подмен. Значения ДВУХ
        // разных замеров не сравниваем (память меняется между вызовами) —
        // только наличие и согласованность полей одного снимка.
        let _real = with_real_measurement();
        let caps = HardwareCapabilities::detect_fresh();
        assert_eq!(caps.logical_cpus, logical_cpus());
        assert_eq!(caps.total_ram_mb, Some(total));
        let a = caps.available_ram_mb.expect("реальный замер доступной");
        assert!(a <= total);
        assert!(caps.free_at_measurement_mb.is_some_and(|f| f <= a));
        assert_ne!(caps.pressure, MemoryPressure::Unknown);
        // Непосредственно следующий detect() берёт тот же снимок из кэша TTL.
        assert_eq!(HardwareCapabilities::detect(), caps);
    }

    /// detect() в тестовых сборках крейта: детерминированные характеристики
    /// (N=8, RAM 16 ГиБ, давление Normal) — production-тесты не зависят от
    /// машины; внешних подмен оценки в production больше нет.
    #[test]
    fn detect_test_default_is_deterministic() {
        let caps = HardwareCapabilities::detect();
        assert_eq!(caps.logical_cpus, TEST_DEFAULT_LOGICAL_CPUS);
        assert_eq!(caps.available_ram_mb, Some(TEST_DEFAULT_RAM_MB));
        assert_eq!(caps.total_ram_mb, Some(TEST_DEFAULT_RAM_MB));
        assert_eq!(caps.pressure, MemoryPressure::Normal);
        assert_eq!(caps.free_at_measurement_mb, None);
    }

    /// Сводная валидация: все поля согласованы; оценка RAM не влияет на
    /// `cpu_ok` (жёсткие инварианты) и не является запретом.
    #[test]
    fn validate_aggregates() {
        let machine = caps(8, 16 * 1024, 4 * 1024);
        let v = validate(&ps(1, 2, 2, 4), &machine, FP32);
        assert!(v.cpu_ok);
        assert_eq!(v.cpu_budget, 8);
        assert!(!v.budget_exceeds_cores);
        assert_eq!(v.planned_pockets, 2);
        assert!(v.ram.fits_estimate);
        assert!(v.ram.advisory().is_none());
        // C×T=16 > N=8 и оценка INT8 вписывается: предупреждение бюджета,
        // предупреждения RAM нет
        let v = validate(&ps(1, 2, 2, 8), &machine, INT8);
        assert!(v.budget_exceeds_cores);
        assert!(v.ram.fits_estimate, "INT8 на 2 Pocket при 4 ГБ вписывается");
        // 8 Pocket FP32 выше оценки 4 ГБ: предупреждение RAM, но cpu_ok
        let v = validate(&ps(2, 4, 8, 2), &machine, FP32);
        assert!(!v.ram.fits_estimate);
        assert_eq!(v.planned_pockets, 8);
        assert!(v.cpu_ok, "RAM-оценка не трогает структурные инварианты");
        assert_eq!(v.ram.advisory_level(), RamAdvisoryLevel::Warning);
        // Низкая оценка не делает валидную конфигурацию невалидной
        let low = validate(&ps(2, 1, 2, 2), &caps(8, 16 * 1024, 2381), FP32);
        assert!(low.cpu_ok);
        assert_eq!(low.ram.advisory_level(), RamAdvisoryLevel::Warning);
    }
}
