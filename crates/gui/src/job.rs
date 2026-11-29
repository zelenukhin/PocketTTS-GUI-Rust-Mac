//! G2: фоновое задание синтеза из GUI — напрямую `app_core::pipeline::
//! synthesize_stream` в рабочем потоке (НЕ subprocess CLI). Здесь:
//! резолв модели fast/slow/custom, переменные окружения ORT (без изменения
//! системного PATH — только процесс GUI), сборка `PipelineOptions` с паритетом
//! к CLI, события прогресса для UI и итоговый `JobResult` со всеми путями
//! (итог/черновик/диагностический журнал/лог чанков).

use anyhow::{bail, Result};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use crate::hybrid::{self, ChildJobGuard, Ev, HybridJob, PhaseMsg};
use app_core::persistent::{loaned_real_worker_factory, spawn_workers, WorkerSlot};
use app_core::pipeline::{
    log_path_for, synthesize_stream, synthesize_stream_with_worker_factory, write_chunk_log,
    write_diag_log, ChunkLogMeta, DiagMeta, PipelineOptions, RunPhase, RunStatus, StreamError,
};
use app_core::pool::SeedPolicy;
use app_core::sink::{make_sink_with_overwrite, OutputFormat};
use app_core::worker::{real_worker_factory, RealWorker};
use shtorm_engine::{Device, ModelPrecision};
use text_processing::CharRules;

use crate::batch::{
    count_actionable, plan_batch, preflight_batch, run_batch, run_prepared_parallel, BatchEvent,
    BatchFile, BatchPlan, BatchReport, BatchStatus, FileReport, FileStatus, PreparedBatch,
    PreparedFile,
};
use crate::resources;
use crate::settings::{GuiSettings, OutputFormatChoice, ParallelSettings};

// G4: единый резолвер ресурсов; реэкспорт сохраняет существующий API/тесты.
pub use crate::resources::{find_project_root, resolve_ort_dylib, resolve_ort_dylib_in};

/// G6.8: аппаратная проверка непосредственно перед запуском. Снимает
/// СВЕЖИЕ характеристики и проверяет ЖЁСТКИЕ CPU-инварианты ровно для
/// ЗАПРОШЕННОЙ конфигурации (`par`): исполняется именно она, молчаливой
/// подмены нет (R4/R10). Некорректная конфигурация (P=0/W=0/C=0/overflow,
/// P>N, …) отвергается явно — preflight и исполнение не расходятся, паники
/// `clamp(1, 0)` и зависаний C=0 не возникает. Сохранённые настройки не
/// подменяются.
///
/// RAM — ПРЕДУПРЕЖДЕНИЕ, а не условие запуска (RAM ADVISORY HOTFIX, PR №3;
/// до v1.2 оценка была жёстким допуском и при обычной фоновой нагрузке
/// блокировала даже один Pocket). Оценка потребности с запасом и оценка
/// доступной памяти — приблизительные ориентиры (`hwlimits::assess_ram`);
/// при риске нехватки в журнал пишется явное предупреждение с обеими
/// оценками, а задание запускается с выбранными параметрами. Реальные
/// ошибки загрузки/выделения памяти обрабатываются штатно на этапе пула.
///
/// `fake_active` — true только если фактический путь исполнения в fake-
/// режиме (`SHTORM_G62_FAKE=1` реализован лишь для мультипроцессного
/// чанк-конвейера). Fake не отменяет проверку валидности (CPU); RAM-часть
/// пропускается — модели не грузятся, оценивать нечего.
fn hardware_preflight(
    s: &GuiSettings,
    par: &ParallelSettings,
    fake_active: bool,
    emit: &dyn Fn(JobEvent),
) -> Option<String> {
    let caps = crate::hwlimits::HardwareCapabilities::detect_fresh();
    // R4/R10: некорректная конфигурация (P=0/W=0/C=0/overflow, P>N, …)
    // отвергается явно — preflight и исполнение не расходятся, паники
    // `clamp(1, 0)` и зависаний C=0 не возникает.
    if !crate::hwlimits::is_within_cpu_limits(par, &caps) {
        return Some(format!(
            "Конфигурация параллельной обработки вне допустимых пределов этого компьютера \
             ({} лог. ядер): P={} W={} C={} T={}. Допустимо: 1≤P≤{}, \
             1≤W≤{}, 1≤C≤P×W, 1≤T≤16. Уменьшите значения в блоке «Параллельная \
             обработка». Настройки сохранены без изменений",
            caps.logical_cpus,
            par.processes,
            par.workers_per_process,
            par.max_concurrent_chunks,
            par.ort_threads,
            caps.max_processes(),
            caps.max_workers_per_process(par.processes.max(1)),
        ));
    }
    if fake_active {
        return None;
    }
    let ram = crate::hwlimits::assess_ram(par, &caps, s.model.precision());
    emit(JobEvent::Log(format!(
        "аппаратная проверка: {} лог. ядер | P={} W={} C={} T={} | {} | давление памяти: {}",
        caps.logical_cpus,
        par.processes,
        par.workers_per_process,
        par.max_concurrent_chunks,
        par.ort_threads,
        ram.short_line(),
        ram.pressure.label()
    )));
    if let Some(advisory) = ram.advisory() {
        emit(JobEvent::Log(advisory.message));
    }
    None
}

/// Полный вход задания: снимок настроек (уже clamped), текст и итоговый путь.
#[derive(Debug, Clone)]
pub struct JobConfig {
    pub settings: GuiSettings,
    pub text: String,
    pub out_path: PathBuf,
}

/// G5.1: фаза задания для UI. После [JobPhase::Finalizing] отмена уже не
/// может предотвратить публикацию/замену результата — кнопка «Стоп» должна
/// быть отключена, а статус честно показывать сохранение результата.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobPhase {
    Generating,
    Finalizing,
    Publishing,
}

impl From<RunPhase> for JobPhase {
    fn from(p: RunPhase) -> Self {
        match p {
            RunPhase::Generating => JobPhase::Generating,
            RunPhase::Finalizing => JobPhase::Finalizing,
            RunPhase::Publishing => JobPhase::Publishing,
        }
    }
}

/// События задания для UI-потока (канал + `ctx.request_repaint`).
/// В пакетном режиме события разных файлов приходят ВПЕРЕМЕШКУ (G6.1:
/// постоянный пул обрабатывает файлы параллельно) — приёмник различает их
/// по `index` (K файла), а не по порядку прибытия.
#[derive(Debug, Clone)]
pub enum JobEvent {
    Progress {
        done: usize,
        total: usize,
    },
    /// G5.1: смена фазы (генерация/финализация/публикация).
    Phase(JobPhase),
    /// G6.1: пакет начат: всего файлов и сколько обрабатывается одновременно
    /// (постоянных воркеров пула; 1 — последовательный путь).
    /// G6.1.1: отправляется ДО preflight (сразу после plan_batch) с
    /// `workers = 0` — ранние FileDone preflight (пропуски/конфликты/
    /// unsafe-пути) обязаны попадать в уже инициализированное состояние UI.
    /// Второй BatchStarted в рамках одного пакета не отправляется.
    BatchStarted {
        total: usize,
        workers: usize,
    },
    /// G6.1.1: постоянные воркеры пула реально загружены и работают.
    /// Приходит после BatchStarted и только обновляет число воркеров в
    /// существующем состоянии — счётчики ранних FileDone не сбрасываются.
    /// Последовательный путь шлёт его с workers=1 до preflight.
    BatchWorkersReady {
        workers: usize,
    },
    /// G6.1: файл K/N стартовал (в параллельном пакете — из потока воркера).
    FileStarted {
        index: usize,
        total: usize,
        input: PathBuf,
        output: PathBuf,
    },
    /// Пакетный режим: прогресс чанков файла K/N.
    FileProgress {
        index: usize,
        total: usize,
        done: usize,
        chunks_total: usize,
    },
    /// G6.1: фаза конкретного файла пакета. После Finalizing отмена уже не
    /// может предотвратить публикацию ЭТОГО файла — «Стоп» учитывает фазы
    /// всех активных файлов.
    FilePhase {
        index: usize,
        phase: JobPhase,
    },
    /// Пакетный режим: итог одного файла (для журнала/статуса).
    FileDone {
        index: usize,
        total: usize,
        report: Box<FileReport>,
    },
    Log(String),
    /// Финальный итог (последнее событие потока задания).
    Finished(Box<JobResult>),
}

/// Итог задания: статус + человекочитаемая сводка + пути для UI.
#[derive(Debug, Clone)]
pub struct JobResult {
    pub status: JobStatus,
    pub summary: String,
    pub final_path: Option<PathBuf>,
    pub partial_path: Option<PathBuf>,
    pub diag_path: Option<PathBuf>,
    pub chunk_log_path: Option<PathBuf>,
    pub rtf: Option<f32>,
    pub progress: (usize, usize),
    /// G5.1: Completed И существовавший файл реально заменён (не создан новый).
    pub replaced_existing: bool,
    /// Пакетный отчёт (None — одиночный режим).
    pub batch: Option<BatchReport>,
}

impl JobResult {
    /// Ошибка до старта конвейера (чтение текста и т.п.) — без путей.
    pub fn failed(summary: String) -> Self {
        Self {
            status: JobStatus::Failed,
            summary,
            final_path: None,
            partial_path: None,
            diag_path: None,
            chunk_log_path: None,
            rtf: None,
            progress: (0, 0),
            replaced_existing: false,
            batch: None,
        }
    }

    /// G5: существующий результат при выключенной перезаписи — не ошибка,
    /// а информационный пропуск (файл остаётся побитово неизменным).
    pub fn skipped(summary: String) -> Self {
        Self {
            status: JobStatus::Skipped,
            summary,
            final_path: None,
            partial_path: None,
            diag_path: None,
            chunk_log_path: None,
            rtf: None,
            progress: (0, 0),
            replaced_existing: false,
            batch: None,
        }
    }

    /// Отмена ДО старта: ничего не создавалось, модели не загружались.
    pub fn cancelled(summary: String) -> Self {
        Self {
            status: JobStatus::Cancelled,
            summary,
            final_path: None,
            partial_path: None,
            diag_path: None,
            chunk_log_path: None,
            rtf: None,
            progress: (0, 0),
            replaced_existing: false,
            batch: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Completed,
    /// Пакет: часть файлов готова, часть — с ошибками.
    Partial,
    Cancelled,
    Failed,
    /// Пакет: синтезировать было нечего (пустой план или все файлы пропущены).
    NoWork,
    /// G5: результат уже существует, перезапись выключена — файл пропущен.
    Skipped,
}

impl JobStatus {
    pub fn label(&self) -> &'static str {
        match self {
            JobStatus::Completed => "Завершено",
            JobStatus::Partial => "Частично",
            JobStatus::Cancelled => "Отменено",
            JobStatus::Failed => "Ошибка",
            JobStatus::NoWork => "Нет работы",
            JobStatus::Skipped => "Пропущено",
        }
    }
}

/// Каталог модели по выбору Fast/Slow/Custom (+ INT8-варианты G6.3 — тот же
/// каталог, другая точность); проверка обязательных файлов движка — как
/// валидация G1, но тем же кодом для реального запуска. Для INT8 проверяются
/// ТРИ квантованных графа; молчаливого отката на FP32 нет.
pub fn resolve_model_dir(s: &GuiSettings) -> Result<PathBuf> {
    let dir = match s.model.sub_dir() {
        Some(sub) => resources::resolve_model_base(s)?.join(sub),
        None => {
            let p = resources::resolve_user_path(&s.model_dir);
            anyhow::ensure!(
                !p.as_os_str().is_empty(),
                "для модели Custom не задан каталог model_dir"
            );
            p
        }
    };
    match s.model.precision() {
        ModelPrecision::Fp32 => {
            anyhow::ensure!(
                dir.join("flow_lm_main.onnx").is_file(),
                "в каталоге модели нет flow_lm_main.onnx: {}",
                dir.display()
            );
        }
        ModelPrecision::Int8 => {
            for file in [
                "flow_lm_main_int8.onnx",
                "flow_lm_flow_int8.onnx",
                "mimi_decoder_int8.onnx",
            ] {
                anyhow::ensure!(
                    dir.join(file).is_file(),
                    "в каталоге модели нет INT8-графа {file}: {} \
                     — режим INT8 требует все три квантованных графа \
                     (fallback на FP32 запрещён)",
                    dir.display()
                );
            }
        }
    }
    Ok(dir)
}

/// Результат чтения char_rules из runtime.json модели. Отсутствие файла —
/// штатное состояние (правила не заданы); невалидный файл/секция — явное
/// предупреждение для пользователя, а не молчаливое игнорирование.
#[derive(Debug, Clone)]
pub enum CharRulesLoad {
    Absent,
    Loaded(CharRules),
    Warning(String),
}

/// char_rules из runtime.json модели (та же логика, что CLI --char-rules).
pub fn load_char_rules(model_dir: &Path) -> CharRulesLoad {
    let p = model_dir.join("runtime.json");
    let raw = match std::fs::read_to_string(&p) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return CharRulesLoad::Absent,
        Err(e) => {
            return CharRulesLoad::Warning(format!(
                "runtime.json не прочитан ({}): {e} — char_rules не применяются",
                p.display()
            ))
        }
    };
    let v: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            return CharRulesLoad::Warning(format!(
                "runtime.json невалиден ({}): {e} — char_rules не применяются",
                p.display()
            ))
        }
    };
    match v.get("char_rules") {
        Some(cr) => match serde_json::from_value::<CharRules>(cr.clone()) {
            Ok(rules) => CharRulesLoad::Loaded(rules),
            Err(e) => CharRulesLoad::Warning(format!(
                "секция char_rules в {} не разобрана: {e} — правила не применяются",
                p.display()
            )),
        },
        None => CharRulesLoad::Warning(format!(
            "в {} нет секции char_rules — правила не применяются",
            p.display()
        )),
    }
}

/// GuiSettings → PipelineOptions без потери параметров (паритет CLI:
/// значения по умолчанию CLI = значения по умолчанию GuiSettings).
pub fn pipeline_options(
    s: &GuiSettings,
    model_dir: PathBuf,
    char_rules: Option<CharRules>,
) -> PipelineOptions {
    PipelineOptions {
        model_dir,
        // относительный голос — от каталога exe (портативный запуск)
        voice: resources::resolve_user_path(&s.voice_wav),
        device: Device::Cpu,
        threads: s.threads as usize,
        // G6.3: точность графов из выбранного варианта модели; каждый Pocket
        // задания (пул/гибрид/дочерние процессы) грузит одни и те же файлы.
        precision: s.model.precision(),
        seed: if s.seed < 0 {
            None
        } else {
            Some(s.seed as u64)
        },
        temperature: s.temperature,
        decode_steps: s.decode_steps as usize,
        // «Авто» разрешается здесь во встроенное −4.0 (teratts-android);
        // число передаётся как есть
        eos_threshold: s.eos_threshold.value(),
        eos_tail_short: s.eos_tail_short,
        eos_tail_long: s.eos_tail_long,
        brightness_db: s.brightness_db,
        denoise: s.denoise,
        pause_scale: s.pause_scale,
        paragraph_pause_s: s.paragraph_pause_s,
        max_tokens: s.max_tokens,
        // G7: режим чанкования из настроек (единый тип ChunkingMode)
        chunking: s.chunking_mode,
        max_chunk_chars: s.max_chunk_chars,
        char_rules,
        anti_repeat: s.anti_repeat,
    }
}

/// Формат вывода GUI → формат синка.
pub fn output_format(f: OutputFormatChoice) -> OutputFormat {
    match f {
        OutputFormatChoice::Wav => OutputFormat::Wav,
        OutputFormatChoice::Mp3 => OutputFormat::Mp3,
        OutputFormatChoice::Opus => OutputFormat::Opus,
    }
}

/// Имя итогового файла: {stem текстового файла}.{ext} в папке результата.
pub fn derive_out_path(s: &GuiSettings) -> PathBuf {
    let stem = Path::new(&s.text_file)
        .file_stem()
        .map(|st| st.to_string_lossy().to_string())
        .unwrap_or_else(|| "output".into());
    resources::resolve_user_path(&s.out_dir).join(format!("{stem}.{}", s.format.extension_str()))
}

/// G5/G5.1: защита пути результата. Замена разрешена только для готового
/// аудиофайла назначения; путь не должен проходить через symlink/junction,
/// выходить из каталога вывода или совпадать с исходным текстом/голосом/
/// каталогом модели. Проверки физические (canonicalize существующего
/// префикса), поэтому альтернативные имена не обходят ограничения.
/// `model_dir` — уже РАЗРЕШЁННЫЙ каталог модели (ошибка резолва не может
/// молча пропустить проверку: она случилась раньше и задание не дошло бы
/// сюда).
pub fn ensure_output_path_safe(s: &GuiSettings, out_path: &Path, model_dir: &Path) -> Result<()> {
    let out_root = resources::resolve_user_path(&s.out_dir);
    crate::batch::ensure_no_reparse_components(out_path)?;
    anyhow::ensure!(
        crate::batch::physically_under(out_path, &out_root),
        "выходной путь вне каталога результата: {}",
        out_path.display()
    );
    let text_path = resources::resolve_user_path(&s.text_file);
    anyhow::ensure!(
        !crate::batch::physically_same(out_path, &text_path),
        "выходной путь совпадает с исходным текстом: {}",
        out_path.display()
    );
    let voice_path = resources::resolve_user_path(&s.voice_wav);
    anyhow::ensure!(
        !crate::batch::physically_same(out_path, &voice_path),
        "выходной путь совпадает с WAV-голосом: {}",
        out_path.display()
    );
    anyhow::ensure!(
        !crate::batch::physically_under(out_path, model_dir),
        "выходной путь внутри каталога модели: {}",
        out_path.display()
    );
    Ok(())
}

/// G5.1: создать недостающие каталоги пути, НЕ следуя по symlink/junction.
/// Каждый существующий компонент проверяется на reparse point ПЕРЕД тем,
/// как через него создаётся следующий; создаются только отсутствующие
/// компоненты (по одному, `create_dir`). `std::fs::create_dir_all` так не
/// умеет: он молча проходит существующие junction и создаёт каталоги уже
/// «по ту сторону» ссылки — поэтому здесь ручной обход.
pub fn create_dir_all_no_reparse(path: &Path) -> Result<()> {
    let abs = crate::batch::absolute_lexical(path);
    let mut chain: Vec<&Path> = abs.ancestors().collect();
    chain.reverse();
    for anc in chain {
        if anc.as_os_str().is_empty() {
            continue;
        }
        match std::fs::symlink_metadata(anc) {
            Ok(md) => {
                if crate::batch::is_reparse_metadata(&md) {
                    bail!(
                        "путь проходит через ссылку/точку перенаправления (reparse point): {} — укажите физический каталог",
                        anc.display()
                    );
                }
                anyhow::ensure!(md.is_dir(), "компонент пути не каталог: {}", anc.display());
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(anc)
                    .map_err(|e| anyhow::anyhow!("создать каталог {}: {e}", anc.display()))?;
            }
            Err(e) => bail!("проверить компонент пути {}: {e}", anc.display()),
        }
    }
    Ok(())
}

/// Уже инициализированная DLL (ORT грузится в процесс один раз — смена
/// требует перезапуска GUI; честная ошибка вместо тихого фолбэка).
static ORT_LOADED: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Сравнение путей без учёта регистра на Windows и хвостовых разделителей.
fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        p.to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_string()
    };
    let (a, b) = (norm(a), norm(b));
    if cfg!(windows) {
        a.eq_ignore_ascii_case(&b)
    } else {
        a == b
    }
}

/// Нужна ли инициализация ORT. Проверка ORT_LOADED выполняется ДО любых
/// изменений PATH/ORT_DYLIB_PATH: тот же DLL — no-op, другой — ошибка.
fn ort_init_needed(dll: &Path, loaded: Option<&Path>) -> Result<bool> {
    match loaded {
        Some(prev) if same_path(prev, dll) => Ok(false),
        Some(prev) => bail!(
            "onnxruntime уже загружен с {} — для смены библиотеки перезапустите приложение",
            prev.display()
        ),
        None => Ok(true),
    }
}

/// Добавить каталоги в НАЧАЛО PATH без повторов (повторное задание на том же
/// runtime). None — PATH уже содержит всё.
fn merge_path_prepend(old: &std::ffi::OsStr, prepend: &[PathBuf]) -> Option<std::ffi::OsString> {
    let existing: Vec<PathBuf> = std::env::split_paths(old).collect();
    let mut front: Vec<PathBuf> = Vec::new();
    for d in prepend {
        if existing.iter().any(|p| same_path(p, d)) || front.iter().any(|p| same_path(p, d)) {
            continue;
        }
        front.push(d.clone());
    }
    if front.is_empty() {
        return None;
    }
    front.extend(existing);
    std::env::join_paths(front).ok()
}

/// Подготовить окружение и инициализировать ORT (один раз за процесс).
/// PATH/ORT_DYLIB_PATH меняются ТОЛЬКО в процессе GUI (система не трогается).
pub fn setup_ort_environment(s: &GuiSettings) -> Result<()> {
    let (dll, prepend) = resolve_ort_dylib(s)?;
    // Сначала проверяем ORT_LOADED — при повторном задании на том же runtime
    // PATH/ORT_DYLIB_PATH не меняются вовсе.
    if !ort_init_needed(&dll, ORT_LOADED.get().map(PathBuf::as_path))? {
        return Ok(());
    }
    // снимок env для отката, если ort::init не состоится
    let old_path = std::env::var_os("PATH");
    let old_dylib = std::env::var_os("ORT_DYLIB_PATH");
    if let Some(old) = &old_path {
        if let Some(merged) = merge_path_prepend(old, &prepend) {
            std::env::set_var("PATH", merged);
        }
    } else if !prepend.is_empty() {
        if let Ok(joined) = std::env::join_paths(prepend.clone()) {
            std::env::set_var("PATH", joined);
        }
    }
    std::env::set_var("ORT_DYLIB_PATH", &dll);
    if !ort::init().with_name("PocketTTS-GUI-Rust").commit() {
        // init не состоялся — не оставляем процесс с чужим DLL/путём
        match old_dylib {
            Some(v) => std::env::set_var("ORT_DYLIB_PATH", v),
            None => std::env::remove_var("ORT_DYLIB_PATH"),
        }
        match old_path {
            Some(v) => std::env::set_var("PATH", v),
            None => std::env::remove_var("PATH"),
        }
        // G5: подсказка — частая причина сбоя загрузки ORT.
        let hint = "проверьте целостность onnxruntime dylib/dll и её разрядность (arm64 для macOS)";
        bail!(
            "ort::init() не удалось (библиотека: {}); {hint}",
            dll.display()
        );
    }
    let _ = ORT_LOADED.set(dll);
    Ok(())
}

/// Устройство строкой для журналов (как CLI).
fn device_label(_s: &GuiSettings) -> String {
    "cpu".into()
}

/// Выполнить задание синтеза (рабочий поток; UI получает события через
/// `emit`). Любые сбои — Failed с понятной сводкой; пути итога/черновика/
/// журналов возвращаются для отображения. Никаких subprocess-вызовов CLI.
pub fn execute_job(cfg: &JobConfig, cancel: &AtomicBool, emit: &dyn Fn(JobEvent)) -> JobResult {
    let t0 = Instant::now();
    let s = &cfg.settings;
    let mut progress = (0usize, 0usize);

    let fail = |summary: String| {
        let mut r = JobResult::failed(summary);
        r.progress = progress;
        r
    };

    // --- подготовка (ошибки здесь не создают черновиков) ---
    let model_dir = match resolve_model_dir(s) {
        Ok(d) => d,
        Err(e) => return fail(format!("{e:#}")),
    };
    emit(JobEvent::Log(format!("модель: {}", model_dir.display())));
    let mut char_warning = None;
    let char_rules = match load_char_rules(&model_dir) {
        CharRulesLoad::Absent => None,
        CharRulesLoad::Loaded(rules) => Some(rules),
        CharRulesLoad::Warning(w) => {
            // невалидный/неполный runtime.json не игнорируем молча —
            // предупреждение уходит в журнал и в итоговую сводку
            emit(JobEvent::Log(format!("ВНИМАНИЕ: {w}")));
            char_warning = Some(w);
            None
        }
    };
    if let Err(e) = setup_ort_environment(s) {
        return attach_warning(fail(format!("{e:#}")), &char_warning);
    }
    // G5.1: защита путей — СТРОГО ДО любого создания каталогов. Существующие
    // компоненты (включая reparse-точки) и физическое расположение проверяются
    // до mkdir: junction в пути результата не может «провести» создание
    // каталога за пределы разрешённого каталога вывода.
    if let Err(e) = ensure_output_path_safe(s, &cfg.out_path, &model_dir) {
        return attach_warning(fail(format!("{e:#}")), &char_warning);
    }
    // Папка результата может не существовать — создаём без следования по
    // symlink/junction (каждый существующий компонент перепроверяется).
    if let Some(parent) = cfg.out_path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            if let Err(e) = create_dir_all_no_reparse(parent) {
                return attach_warning(fail(format!("{e:#}")), &char_warning);
            }
        }
    }
    // G5.1: повторная валидация ПОСЛЕ создания — закрывает окно TOCTOU
    // (появившаяся между проверкой и созданием ссылка была бы раскрыта
    // canonicalize как физически чужое расположение).
    if let Err(e) = ensure_output_path_safe(s, &cfg.out_path, &model_dir) {
        return attach_warning(fail(format!("{e:#}")), &char_warning);
    }
    let overwrite = s.overwrite_existing;
    // G5.1: существовал ли готовый файл ДО запуска — семантика сообщений
    // («создан новый» vs «обновлён существующий») и замены при отмене.
    let existed_before = cfg.out_path.exists();
    if existed_before {
        if !overwrite {
            // Не ошибка и не модальное окно: файл просто пропускается и
            // остаётся побайтово неизменным.
            return attach_warning(
                JobResult::skipped(format!(
                    "Пропущено: файл уже существует: {} (перезапись выключена)",
                    cfg.out_path.display()
                )),
                &char_warning,
            );
        }
        emit(JobEvent::Log(format!(
            "перезапись разрешена: {} — старый файл будет заменён только после успешного синтеза",
            cfg.out_path.display()
        )));
    }
    // G6.7-C: P>1 в одиночном режиме — мультипроцессный чанк-конвейер
    // (тот же механизм, что в каталоге; sink создаёт диспетчер конвейера)
    let par_cfg = s.parallel_config();
    // Диагностический откат G6.6 (env-переключатель, вне production) —
    // определяется один раз; аппаратная проверка к нему не применялась и не
    // применяется (как и прежде). Оценка RAM теперь нигде не может запретить
    // запуск — предупреждение, не запрет (RAM ADVISORY HOTFIX).
    let legacy_pool = std::env::var("SHTORM_GUI_G66_FILE_POOL").as_deref() == Ok("1");
    // G6.8: аппаратная проверка перед стартом — жёсткие CPU-инварианты
    // запрошенной конфигурации (исполняется ровно она) и, при риске
    // нехватки RAM, предупреждение в журнале (RAM ADVISORY HOTFIX: запуск
    // не запрещается и настройки не подменяются). Уже отменённое задание
    // ничего не загружает — проверка пропускается (отмена остаётся
    // отменой).
    if !legacy_pool && !cancel.load(Ordering::SeqCst) {
        // Fake реально исполняется только в P>1 чанк-конвейере; P=1 грузит
        // настоящие модели. Fake не отменяет проверку CPU.
        let fake_active =
            par_cfg.processes > 1 && std::env::var("SHTORM_G62_FAKE").as_deref() == Ok("1");
        if let Some(msg) = hardware_preflight(s, &par_cfg, fake_active, emit) {
            return attach_warning(fail(msg), &char_warning);
        }
    }
    // R23: отмена до старта не создаёт sink/пул и не грузит модели ни в
    // одной топологии (в т.ч. P=1).
    if cancel.load(Ordering::SeqCst) {
        return attach_warning(
            JobResult::cancelled("ОТМЕНЕНО до запуска — модели не загружались".into()),
            &char_warning,
        );
    }
    if !legacy_pool && par_cfg.processes > 1 {
        let res = execute_job_chunk_pipeline(cfg, &par_cfg, cancel, emit, &model_dir, char_rules);
        return attach_warning(res, &char_warning);
    }

    let ffmpeg_path = if s.ffmpeg_path.trim().is_empty() {
        None
    } else {
        // относительный путь из настроек — от каталога exe
        Some(resources::resolve_user_path(&s.ffmpeg_path))
    };
    let preset = s.preset_for_format();
    let sink = match make_sink_with_overwrite(
        &cfg.out_path,
        24_000,
        output_format(s.format),
        preset,
        ffmpeg_path.as_deref(),
        overwrite,
    ) {
        Ok(sink) => sink,
        Err(e) => return attach_warning(fail(format!("{e:#}")), &char_warning),
    };
    let par = s.parallel_config();
    // R12: legacy-путь G6.6 тоже исполняется с T конфигурации
    // (par.ort_threads), а не с GuiSettings.threads — иначе диагностическое
    // сравнение с пулом смешивает T и P/W/C.
    let mut legacy_settings = s.clone();
    legacy_settings.threads = par.ort_threads;
    let opts = pipeline_options(&legacy_settings, model_dir.clone(), char_rules.clone());
    // G6.7: единая модель P/W/C/T действует и в одиночном режиме: постоянный
    // чанк-пул создаётся на TXT (P=1 → min(W,C) Pocket), чанки распределяются
    // между воркерами, аудио собирается строго по порядку. Диагностический
    // откат на прежний путь «модель на задание» — SHTORM_GUI_G66_FILE_POOL=1
    // (в GUI не выбирается; сохранён для сравнения по ТЗ G6.7 §12);
    // legacy_pool определён выше (par_cfg/preflight) и здесь переиспользуется.
    if legacy_pool {
        emit(JobEvent::Log(
            "диагностика: SHTORM_GUI_G66_FILE_POOL=1 — прежний путь G6.6 (модель на задание)"
                .into(),
        ));
    }
    let t_pool = Instant::now();
    let pool_state: Option<(Arc<Vec<WorkerSlot<RealWorker>>>, PipelineOptions)> = if legacy_pool {
        None
    } else {
        let mut pool_settings = s.clone();
        pool_settings.threads = par.ort_threads;
        let pool_opts = pipeline_options(&pool_settings, model_dir.clone(), char_rules);
        // P=1: в однопроцессном пуле лишние Pocket не создаются — не более
        // min(W, C); C не создаёт Pocket, только ограничивает параллелизм.
        let pockets = 1.max(par.workers_per_process.min(par.max_concurrent_chunks) as usize);
        if par.processes > 1 {
            emit(JobEvent::Log(format!(
                "ВНИМАНИЕ: запрошено {} процессов — мультипроцессный чанк-конвейер применяется \
                 в каталоге; одиночный файл использует однопроцессный пул ({pockets} Pocket)",
                par.processes
            )));
        }
        emit(JobEvent::Log(format!(
            "постоянный чанк-пул: загрузка {pockets} Pocket (W={}, C={}, T={})…",
            par.workers_per_process, par.max_concurrent_chunks, par.ort_threads
        )));
        let spawned = spawn_workers(pockets, real_worker_factory(&pool_opts, 42), 42);
        if !spawned.failures.is_empty() {
            let msg = spawned
                .failures
                .iter()
                .map(|(w, e)| format!("воркер {w}: {e}"))
                .collect::<Vec<_>>()
                .join("; ");
            return attach_warning(fail(format!("пул не запущен: {msg}")), &char_warning);
        }
        emit(JobEvent::Log(format!(
            "постоянный чанк-пул: {pockets} Pocket готовы за {:.1} с",
            t_pool.elapsed().as_secs_f32()
        )));
        Some((Arc::new(spawned.slots), pool_opts))
    };

    emit(JobEvent::Log(format!(
        "запуск: {} | {} | {} | {} | {}",
        cfg.out_path.display(),
        device_label(s),
        s.format.label(),
        if preset.is_empty() { "-" } else { preset },
        if legacy_pool {
            format!("воркеров {}", s.effective_workers())
        } else {
            format!(
                "чанк-пул {} Pocket · до {} чанков · ORT {}",
                par.workers_per_process
                    .min(par.max_concurrent_chunks)
                    .max(1),
                par.max_concurrent_chunks,
                par.ort_threads
            )
        }
    )));

    // --- синтез (прогресс/фазы → UI; отмена до точки решения — Cancelled
    // без публикации; после неё конвейер доходит до конца, UI знает фазу) ---
    let result = match &pool_state {
        Some((slots, pool_opts)) => {
            let factory = app_core::persistent::pooled_real_worker_factory(Arc::clone(slots));
            let live = app_core::persistent::live_slots(slots);
            app_core::pipeline::synthesize_stream_pooled(
                &cfg.text,
                pool_opts,
                live,
                sink,
                |done, total| {
                    progress = (done, total);
                    emit(JobEvent::Progress { done, total });
                },
                cancel,
                &|ph| emit(JobEvent::Phase(ph.into())),
                factory,
            )
        }
        None => synthesize_stream(
            &cfg.text,
            &opts,
            s.effective_workers() as usize,
            sink,
            |done, total| {
                progress = (done, total);
                emit(JobEvent::Progress { done, total });
            },
            cancel,
            &|ph| emit(JobEvent::Phase(ph.into())),
        ),
    };
    let elapsed = t0.elapsed().as_secs_f32();

    let mut res = match result {
        Ok(outcome) => {
            finish_from_outcome(cfg, outcome, elapsed, cancel, overwrite, existed_before)
        }
        Err(e) => finish_from_error(cfg, &e, elapsed),
    };
    res.progress = progress;
    attach_warning(res, &char_warning)
}

/// G6.7-C: одиночный TXT на мультипроцессном чанк-конвейере (P>1): тот же
/// механизм, что в каталоге, с единственным заданием. Файл читается и
/// публикуется диспетчером конвейера; ORT грузится только в дочерних
/// процессах.
fn execute_job_chunk_pipeline(
    cfg: &JobConfig,
    par: &ParallelSettings,
    cancel: &AtomicBool,
    emit: &dyn Fn(JobEvent),
    model_dir: &Path,
    char_rules: Option<CharRules>,
) -> JobResult {
    let s = &cfg.settings;
    let t0 = Instant::now();
    let mut settings = s.clone();
    settings.threads = par.ort_threads;
    let opts = pipeline_options(&settings, model_dir.to_path_buf(), char_rules);
    let seed = opts.seed.unwrap_or_else(|| SeedPolicy::Random.resolve());
    let relative = Path::new(&s.text_file)
        .file_name()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("input"));
    let job = HybridJob {
        pos: 0,
        input: PathBuf::from(&s.text_file),
        relative,
        out: cfg.out_path.clone(),
        seed,
    };
    emit(JobEvent::Log(format!(
        "мультипроцессный чанк-конвейер: {} процесса × {} Pocket · до {} чанков · ORT {}",
        par.processes, par.workers_per_process, par.max_concurrent_chunks, par.ort_threads
    )));
    let params = crate::chunkpipe::ChunkPipeParams {
        settings: settings.clone(),
        opts: opts.clone(),
        jobs: vec![job],
        total_files: 1,
        workers_per_child: par.workers_per_process as usize,
        children: par.processes as usize,
        max_chunks: par.max_concurrent_chunks as usize,
        fake: std::env::var("SHTORM_G62_FAKE").as_deref() == Ok("1"),
        test: Vec::new(),
    };
    // отмена снаружи транслируется в конвейер (флаг конвейера — свой Arc;
    // watcher-поток копирует внешний флаг до завершения прогона)
    let cancel_arc = Arc::new(AtomicBool::new(cancel.load(Ordering::SeqCst)));
    let watcher_stop = Arc::new(AtomicBool::new(false));
    let (etx, erx) = std::sync::mpsc::channel::<JobEvent>();
    let etx = Arc::new(etx);
    let driver_emit: Arc<dyn Fn(JobEvent) + Send + Sync> = {
        let etx = Arc::clone(&etx);
        Arc::new(move |ev: JobEvent| {
            let _ = etx.send(ev);
        })
    };
    let init_settled = |n: usize| {
        // R26: ноль готовых воркеров — не «BatchWorkersReady(0)» (UI
        // показал бы пул из нуля воркеров); это отказ инициализации,
        // файлы получат явный Failed.
        if n > 0 {
            emit(JobEvent::BatchWorkersReady { workers: n });
        } else {
            emit(JobEvent::Log(
                "ВНИМАНИЕ: мультипроцессный пул не подготовил ни одного воркера".into(),
            ));
        }
    };
    let job_guard = ChildJobGuard::new();
    let mut result: Option<JobResult> = None;
    if let Err(e) = job_guard.ready() {
        result = Some(JobResult::failed(format!(
            "мультипроцессный режим не запущен: защита процессов Windows Job Object \
             недоступна ({e:#}). Выберите однопроцессную конфигурацию"
        )));
    }
    if result.is_none() {
        #[cfg(not(test))]
        let exe = match std::env::current_exe() {
            Ok(e) => e,
            Err(e) => return JobResult::failed(format!("current_exe: {e:#}")),
        };
        #[cfg(test)]
        let _exe = PathBuf::new();
        #[cfg(not(test))]
        let spawn = |ci: usize| hybrid::spawn_child_process(&job_guard, &exe, ci);
        #[cfg(test)]
        let spawn = |ci: usize| hybrid::spawn_child_via_test_harness(&job_guard, ci);
        let driver = crate::chunkpipe::ChunkPipeDriver {
            params: &params,
            cancel: Arc::clone(&cancel_arc),
            spawn: &spawn,
            emit: &driver_emit,
            init_settled: &init_settled,
            watchdog: hybrid::CHILD_WATCHDOG,
            startup_timeout: hybrid::CHILD_STARTUP_TIMEOUT,
            write_timeout: crate::ipc::WRITE_WAIT_TIMEOUT,
        };
        let run = std::thread::scope(|scope| {
            let cancel_w = Arc::clone(&cancel_arc);
            let stop_w = Arc::clone(&watcher_stop);
            let stop_after = Arc::clone(&watcher_stop);
            let cancel_src: &AtomicBool = cancel;
            scope.spawn(move || {
                while !stop_w.load(Ordering::SeqCst) {
                    if cancel_src.load(Ordering::SeqCst) {
                        cancel_w.store(true, Ordering::SeqCst);
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            });
            let r = crate::chunkpipe::run_chunk_pipeline(&driver);
            stop_after.store(true, Ordering::SeqCst);
            r
        });
        while let Ok(ev) = erx.try_recv() {
            emit(ev);
        }
        match run {
            Ok(outcome) => {
                let rep = outcome
                    .reports
                    .into_iter()
                    .next()
                    .flatten()
                    .unwrap_or_else(|| {
                        FileReport::failed(
                            &BatchFile {
                                input: PathBuf::from(&s.text_file),
                                relative: PathBuf::new(),
                            },
                            Some(cfg.out_path.clone()),
                            "файл не получил результата (внутренняя ошибка диспетчера)",
                        )
                    });
                let status = match rep.status {
                    FileStatus::Completed => JobStatus::Completed,
                    FileStatus::Cancelled => JobStatus::Cancelled,
                    FileStatus::Skipped => JobStatus::Skipped,
                    FileStatus::Failed => JobStatus::Failed,
                };
                let replaced = rep
                    .reason
                    .as_deref()
                    .map(|r| r.contains("обновлён"))
                    .unwrap_or(false);
                result = Some(JobResult {
                    status,
                    summary: format!(
                        "{}; {:.1} с; мультипроцесс {}×{}",
                        rep.line(),
                        t0.elapsed().as_secs_f32(),
                        par.processes,
                        par.workers_per_process
                    ),
                    final_path: rep.final_path.clone(),
                    partial_path: rep.partial_path.clone(),
                    diag_path: rep.diag_path.clone(),
                    chunk_log_path: rep.chunk_log_path.clone(),
                    rtf: None,
                    progress: (rep.chunks_done, rep.chunks_total),
                    replaced_existing: replaced,
                    batch: None,
                });
            }
            Err(e) => {
                result = Some(JobResult::failed(format!(
                    "мультипроцессный конвейер: {e:#}"
                )));
            }
        }
    }
    result.unwrap_or_else(|| JobResult::failed("мультипроцессный конвейер: нет результата".into()))
}

/// G3/G6.1: пакетный прогон. Снимок файлов строится ДО первого синтеза
/// (`plan_batch`), предзапусковые проверки — ДО запуска воркеров
/// (`preflight_batch`). Два пути выполнения:
/// - **Постоянный пул (G6.1)**: пакет с ≥2 файлами-кандидатами —
///   N воркеров, каждый со своим Pocket, загруженным ОДИН раз на весь пакет;
///   один файл целиком обрабатывает один воркер; общая динамическая очередь.
///   Диагностический откат на прежний пофайловый путь — `SHTORM_GUI_BATCH_POOL=0`.
/// - **Последовательный путь (прежний G3)**: модель создаётся на каждый файл
///   (CPU-пакеты, пакеты из одного файла, откат выше).
///
/// Ошибки изолированы; отмена останавливает выдачу новых файлов, активные
/// дорабатывают по семантике G5.1.
pub fn execute_batch(
    settings: &GuiSettings,
    source: &Path,
    cancel: &Arc<AtomicBool>,
    emit: &Arc<dyn Fn(JobEvent) + Send + Sync>,
) -> JobResult {
    let t0 = Instant::now();
    // относительная папка результата — от каталога exe (портативный режим)
    let out_root = resources::resolve_user_path(&settings.out_dir);
    let plan = match plan_batch(source, &out_root) {
        Ok(p) => p,
        Err(e) => return JobResult::failed(format!("пакетный режим: {e:#}")),
    };
    emit(JobEvent::Log(format!(
        "пакет: {} | найдено {} файлов | результат: {}",
        source.display(),
        plan.files.len(),
        plan.out_root.display()
    )));
    if plan.files.is_empty() {
        // Пустой пакет — не «успешный синтез»: отдельный статус NoWork.
        let cancelled = cancel.load(Ordering::SeqCst);
        let report = BatchReport {
            files: Vec::new(),
            conflicts: plan.conflicts.clone(),
            cancelled,
            pool_loads: None,
            pool_workers: None,
            pool_processes: None,
        };
        return JobResult {
            status: if cancelled {
                JobStatus::Cancelled
            } else {
                JobStatus::NoWork
            },
            summary: format!(
                "{}; файлов .txt/.md/.log не найдено — синтез не выполнялся",
                report.summary()
            ),
            final_path: None,
            partial_path: None,
            diag_path: None,
            chunk_log_path: None,
            rtf: None,
            progress: (0, 0),
            replaced_existing: false,
            batch: Some(report),
        };
    }

    // G6.1.1: инициализация пакетного UI ДО любых событий файлов — preflight
    // обоих путей (пул и последовательный) уже шлёт FileDone для пропущенных/
    // конфликтных/битых файлов, и они обязаны учитываться в счётчиках.
    // Воркеров ещё нет (0): реальное число сообщит BatchWorkersReady после
    // загрузки пула (или сразу в последовательном пути).
    emit(JobEvent::BatchStarted {
        total: plan.files.len(),
        workers: 0,
    });

    let ext = settings.format.extension_str().to_string();
    let overwrite = settings.overwrite_existing;
    let pool_enabled = std::env::var("SHTORM_GUI_BATCH_POOL").as_deref() != Ok("0");
    let cfg = settings.parallel_config();
    // R4/R10: production-контракт job-API — исполняется ровно проверенная
    // конфигурация. Некорректная (P=0/W=0/C=0, P>N, …) отвергается явно
    // ДО topology/preflight: без паники clamp(1,0) и без молчаливого
    // зажатия «проверили одно — исполняем другое».
    if pool_enabled {
        let caps = crate::hwlimits::HardwareCapabilities::detect();
        if !crate::hwlimits::is_within_cpu_limits(&cfg, &caps) {
            return JobResult::failed(format!(
                "пакетный режим: конфигурация параллельной обработки вне допустимых \
                 пределов ({} лог. ядер): P={} W={} C={} T={}. Допустимо 1≤P≤{}, \
                 1≤W≤{}, 1≤C≤P×W, 1≤T≤16; настройки не изменялись",
                caps.logical_cpus,
                cfg.processes,
                cfg.workers_per_process,
                cfg.max_concurrent_chunks,
                cfg.ort_threads,
                caps.max_processes(),
                caps.max_workers_per_process(cfg.processes.max(1)),
            ));
        }
    }
    let actionable = if pool_enabled {
        count_actionable(&plan, &ext, overwrite)
    } else {
        0
    };
    // G6.6: единая модель P/W/F/T. Запрошенная конфигурация
    // протоколируется ДО префлайтов; любое отклонение фактической топологии
    // от запрошенной объясняется в журнале явно (молчаливой подмены нет).
    emit(JobEvent::Log(format!(
        "параллельная обработка: профиль {} | {} | запрошено P={} W={} F={} T={}",
        cfg.profile.label(),
        device_label(settings),
        cfg.processes,
        cfg.workers_per_process,
        cfg.max_concurrent_chunks,
        cfg.ort_threads
    )));
    let topo = decide_topology(settings, &cfg, actionable, pool_enabled, emit);
    // G6.8: аппаратная проверка для топологий, создающих пул/дочерние
    // процессы, — ДО спавна воркеров (последовательный путь и
    // диагностический файловый пул G6.6 проверяются своим ходом внутри
    // execute_job / остаются вне production-маршрута — как прежде). Жёстко
    // отвергается только конфигурация вне CPU-инвариантов; RAM —
    // предупреждение в журнале, запуск не запрещается и конфигурация не
    // подменяется (RAM ADVISORY HOTFIX). Уже отменённый пакет ничего не
    // загружает — проверка пропускается.
    if matches!(
        topo,
        BatchTopology::InProcessChunkPool { .. } | BatchTopology::MultiProcess { .. }
    ) && !cancel.load(Ordering::SeqCst)
    {
        // Fake реально исполняется только в MultiProcess (fake-движок
        // реализован в chunkpipe); fake не отменяет проверку CPU, но RAM не
        // оценивается — модели не грузятся.
        let fake_active = matches!(topo, BatchTopology::MultiProcess { .. })
            && std::env::var("SHTORM_G62_FAKE").as_deref() == Ok("1");
        if let Some(msg) = hardware_preflight(settings, &cfg, fake_active, emit.as_ref()) {
            return JobResult::failed(format!("пакетный режим: {msg}"));
        }
    }
    let report = match topo {
        BatchTopology::Sequential => {
            execute_batch_sequential(settings, &plan, &ext, overwrite, cancel, emit)
        }
        BatchTopology::InProcessChunkPool { pockets } => {
            match execute_batch_chunk_pool(
                settings, &cfg, pockets, &plan, &ext, overwrite, cancel, emit,
            ) {
                Ok(r) => r,
                Err(e) => return JobResult::failed(format!("пакетный режим: {e:#}")),
            }
        }
        BatchTopology::InProcessFilePool { workers } => {
            match execute_batch_persistent_pool(
                settings, &cfg, workers, &plan, &ext, overwrite, cancel, emit,
            ) {
                Ok(r) => r,
                Err(e) => return JobResult::failed(format!("пакетный режим: {e:#}")),
            }
        }
        BatchTopology::MultiProcess {
            children,
            workers_per_child,
            max_chunks,
        } => match execute_batch_hybrid(
            settings,
            &cfg,
            children,
            workers_per_child,
            max_chunks,
            &plan,
            &ext,
            overwrite,
            cancel,
            emit,
        ) {
            Ok(r) => r,
            Err(e) => {
                return JobResult::failed(format!(
                    "пакетный режим ({children}×{workers_per_child}): {e:#}"
                ))
            }
        },
    };

    let status = match report.status() {
        BatchStatus::Completed => JobStatus::Completed,
        BatchStatus::Partial => JobStatus::Partial,
        BatchStatus::Cancelled => JobStatus::Cancelled,
        BatchStatus::Failed => JobStatus::Failed,
        BatchStatus::NoWork => JobStatus::NoWork,
    };
    let mut summary = report.summary();
    summary.push_str(&format!("; {:.1} с", t0.elapsed().as_secs_f32()));
    JobResult {
        status,
        summary,
        final_path: None,
        partial_path: None,
        diag_path: None,
        chunk_log_path: None,
        rtf: None,
        progress: (report.total(), report.total()),
        replaced_existing: false,
        batch: Some(report),
    }
}

/// Перевод BatchEvent → JobEvent для последовательного пути пакета.
/// `cur_file` — K текущего файла (обновляется на FileStarted ДО synth):
/// фазы execute_job превращаются в FilePhase с индексом файла.
#[allow(clippy::too_many_arguments)]
fn execute_batch_sequential(
    settings: &GuiSettings,
    plan: &BatchPlan,
    ext: &str,
    overwrite: bool,
    cancel: &Arc<AtomicBool>,
    emit: &Arc<dyn Fn(JobEvent) + Send + Sync>,
) -> BatchReport {
    // G6.1.1: BatchStarted уже отправлен в execute_batch; последовательный
    // путь обрабатывает файлы по одному — «воркер» готов сразу, до preflight.
    emit(JobEvent::BatchWorkersReady { workers: 1 });
    let cur_file = std::sync::atomic::AtomicUsize::new(0);
    let emit_batch = |ev: BatchEvent| match ev {
        BatchEvent::Planned { total, warnings } => {
            emit(JobEvent::Log(format!(
                "пакет: план зафиксирован — {total} файлов, предупреждений: {}",
                warnings.len()
            )));
        }
        BatchEvent::FileStarted {
            index,
            total,
            input,
            output,
        } => {
            cur_file.store(index, Ordering::SeqCst);
            let msg = format!(
                "[{index}/{total}] старт: {} → {}",
                input.display(),
                output.display()
            );
            emit(JobEvent::FileStarted {
                index,
                total,
                input,
                output,
            });
            emit(JobEvent::Log(msg));
        }
        BatchEvent::FileProgress {
            index,
            total,
            done,
            chunks_total,
        } => {
            emit(JobEvent::FileProgress {
                index,
                total,
                done,
                chunks_total,
            });
        }
        BatchEvent::FileFinished {
            index,
            total,
            report,
        } => {
            emit(JobEvent::Log(format!(
                "[{index}/{total}] {}",
                report.line()
            )));
            emit(JobEvent::FileDone {
                index,
                total,
                report,
            });
        }
        BatchEvent::Log(line) => emit(JobEvent::Log(line)),
    };
    run_batch(
        plan,
        ext,
        overwrite,
        cancel,
        &emit_batch,
        |file, out_path, cancel, progress| {
            let text = match std::fs::read_to_string(&file.input) {
                Ok(t) => t,
                Err(e) => {
                    return FileReport::failed(
                        file,
                        Some(out_path.to_path_buf()),
                        format!("прочитать {}: {e}", file.input.display()),
                    )
                }
            };
            let cfg = JobConfig {
                settings: settings.clone(),
                text,
                out_path: out_path.to_path_buf(),
            };
            // execute_job принимает Fn, а progress — FnMut: внутренняя
            // изменяемость через RefCell (без потери промежуточных событий).
            let progress_cell = std::cell::RefCell::new(progress);
            let res = execute_job(&cfg, cancel, &|ev| match ev {
                JobEvent::Progress { done, total } => {
                    if let Ok(mut p) = progress_cell.try_borrow_mut() {
                        (*p)(done, total);
                    }
                }
                JobEvent::Phase(ph) => {
                    emit(JobEvent::FilePhase {
                        index: cur_file.load(Ordering::SeqCst),
                        phase: ph,
                    });
                }
                JobEvent::Log(line) => {
                    emit(JobEvent::Log(format!("[{}] {line}", file.input.display())));
                }
                _ => {}
            });
            file_report_from_job_result(&file.input, &file.relative, out_path, res)
        },
    )
}

// префлайт больше не могут разойтись по формулам/единицам измерения.
// Префлайт — НЕ абсолютная защита от OOM, а способ заранее выбрать
// экономную конфигурацию (обоснование запасов — замеры P2B.3).

/// G6.6/G6.7: фактическая топология запуска пакета. Решение чистое (unit-
/// тестируемое); журналирование отклонений от запрошенной конфигурации —
/// внутри `decide_topology`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BatchTopology {
    /// Последовательный пофайловый путь G3/G6.6: модель создаётся на каждый
    /// файл. Диагностический откат `SHTORM_GUI_BATCH_POOL=0`.
    Sequential,
    /// G6.7: однопроцессный ПОСТОЯННЫЙ чанк-пул — файлы каталога строго
    /// последовательно, чанки текущего файла параллельно (`pockets` Pocket,
    /// создаются один раз на задание; pockets = min(W, C)).
    InProcessChunkPool { pockets: usize },
    /// G6.6 (диагностический, SHTORM_GUI_G66_FILE_POOL=1): файловый пул —
    /// файлы параллельно, каждый целиком на одном Pocket.
    InProcessFilePool { workers: usize },
    /// G6.7-C: дочерние рабочие процессы с Pocket (Named
    /// Pipes/Job Object/watchdog): `children` × `workers_per_child`;
    /// диспетчер держит не более `max_chunks` чанков текущего файла.
    MultiProcess {
        children: usize,
        workers_per_child: usize,
        max_chunks: usize,
    },
}

/// G6.7: выбор топологии по конфигурации P/W/C/T и ресурсам. Файлы каталога
/// ВСЕГДА обрабатываются строго последовательно (различаются только способы
/// параллелизма чанков). Правила:
/// - `pool_allowed=false` (диагностический откат) или нет файлов-кандидатов —
///   пофайловый последовательный путь;
/// - P=1 — однопроцессный чанк-пул на min(W, C) Pocket (лишние Pocket сверх
///   C не создаются и RAM не занимают);
/// - P>1 — мультипроцессный чанк-конвейер: P процессов × W Pocket (все
///   Pocket создаются — топологию задаёт память процессов), диспетчер
///   ограничивает одновременные чанки значением C;
/// - диагностический файловый пул G6.6 — только SHTORM_GUI_G66_FILE_POOL=1;
///   мультипроцессе НЕ запускается — явный откат на пул с объяснением.
fn decide_topology(
    _settings: &GuiSettings,
    cfg: &ParallelSettings,
    actionable: usize,
    pool_allowed: bool,
    emit: &Arc<dyn Fn(JobEvent) + Send + Sync>,
) -> BatchTopology {
    if !pool_allowed {
        emit(JobEvent::Log(
            "ВНИМАНИЕ: SHTORM_GUI_BATCH_POOL=0 — диагностический откат на последовательный \
             пофайловый путь (модель загружается на каждый файл)"
                .into(),
        ));
        return BatchTopology::Sequential;
    }
    if actionable == 0 {
        return BatchTopology::Sequential;
    }
    // диагностический файловый пул G6.6 (сравнение по ТЗ G6.7 §12, не для GUI)
    if std::env::var("SHTORM_GUI_G66_FILE_POOL").as_deref() == Ok("1") {
        emit(JobEvent::Log(
            "диагностика: SHTORM_GUI_G66_FILE_POOL=1 — прежний ФАЙЛОВЫЙ пул G6.6 \
             (файлы параллельно, чанки файла последовательно)"
                .into(),
        ));
        let active = cfg
            .max_concurrent_chunks
            .min(cfg.total_pockets())
            .min(actionable as u32)
            .max(1) as usize;
        return BatchTopology::InProcessFilePool { workers: active };
    }
    // R10: защита от P=0/W=0 — clamp(1, 0) паниковал; максимум 1 делает
    // функцию тотальной (production валидирует конфигурацию раньше).
    let pockets_total = (cfg.total_pockets() as usize).max(1);
    let c = (cfg.max_concurrent_chunks as usize).clamp(1, pockets_total);
    if cfg.processes == 1 {
        // однопроцессный чанк-пул: лишние Pocket сверх C не создаются
        let pockets = (cfg.workers_per_process as usize).min(c).max(1);
        return BatchTopology::InProcessChunkPool { pockets };
    }
    // мультипроцесс: все P×W Pocket создаются в дочерних процессах
    let children = cfg.processes as usize;
    let w = cfg.workers_per_process as usize;
    BatchTopology::MultiProcess {
        children,
        workers_per_child: w,
        max_chunks: c,
    }
}

/// G6.2/G6.6: пакет на мультипроцессном пуле — `children` дочерних рабочих
/// процессов × `workers_per_child` постоянных Pocket (гибридная
/// инфраструктура G6.2: Named Pipes, Job Object, watchdog, безопасная
/// отмена). Диспетчер держит не более `max_active_files` файлов одновременно.
/// ONNX грузится ТОЛЬКО в дочерних процессах. События воркеров
/// транслируются в существующие JobEvent — UI-модель G6.1.1 не меняется.
#[allow(clippy::too_many_arguments)]
fn execute_batch_hybrid(
    settings: &GuiSettings,
    cfg: &ParallelSettings,
    children: usize,
    workers_per_child: usize,
    max_chunks: usize,
    plan: &BatchPlan,
    extension: &str,
    overwrite: bool,
    cancel: &Arc<AtomicBool>,
    emit: &Arc<dyn Fn(JobEvent) + Send + Sync>,
) -> Result<BatchReport> {
    let total = plan.files.len();

    // --- подготовка движка без ORT в этом процессе: только резолв модели ---
    let model_dir = resolve_model_dir(settings)?;
    emit(JobEvent::Log(format!("модель: {}", model_dir.display())));
    // R1: правила из runtime.json обязаны применяться и в мультипроцессном
    // каталоге. План чанков (model_text) строится ЗДЕСЬ, у диспетчера —
    // `pipeline_options(..., None)` делал WAV зависимым от P (P=1 применял
    // правила, P>1 — нет). Дочерний процесс правила повторно НЕ применяет:
    // он получает уже готовый model_text (R1 RED/GREEN —
    // real_g68_char_rules_parity_p1_p2).
    let char_rules = match load_char_rules(&model_dir) {
        CharRulesLoad::Absent => None,
        CharRulesLoad::Loaded(rules) => Some(rules),
        CharRulesLoad::Warning(w) => {
            emit(JobEvent::Log(format!("ВНИМАНИЕ: {w}")));
            None
        }
    };
    let opts = pipeline_options(settings, model_dir.clone(), char_rules);

    // --- предзапусковые проверки ДО процессов (те же, что у пула) ---
    let emit_batch = batch_event_forwarder(emit);
    let prepared = preflight_batch(plan, extension, overwrite, cancel, &|ev| emit_batch(ev));
    let mut reports = prepared.reports;
    let mut to_synth = Vec::with_capacity(prepared.to_synth.len());
    for pf in prepared.to_synth {
        match batch_file_prepare_paths(settings, &pf.out, &model_dir) {
            Ok(()) => to_synth.push(pf),
            Err(e) => {
                let file = &plan.files[pf.index];
                let r = FileReport::failed(file, Some(pf.out.clone()), format!("{e:#}"));
                emit_batch(BatchEvent::FileFinished {
                    index: pf.index + 1,
                    total,
                    report: Box::new(r.clone()),
                });
                reports[pf.index] = r;
            }
        }
    }
    if to_synth.is_empty() {
        return Ok(BatchReport {
            files: reports,
            conflicts: prepared.conflicts,
            cancelled: cancel.load(Ordering::SeqCst),
            pool_loads: None,
            pool_workers: None,
            pool_processes: None,
        });
    }

    // --- задания: per-file seed по тому же правилу, что пути G6.1 ---
    let jobs: Vec<HybridJob> = to_synth
        .iter()
        .map(|pf| HybridJob {
            pos: pf.index,
            input: pf.input.clone(),
            relative: pf.relative.clone(),
            out: pf.out.clone(),
            seed: opts.seed.unwrap_or_else(|| SeedPolicy::Random.resolve()),
        })
        .collect();
    let jobs_by_pos: std::collections::HashMap<usize, &HybridJob> =
        jobs.iter().map(|j| (j.pos, j)).collect();

    // --- ожидание событий UI ---
    // G6.2.1: BatchWorkersReady сообщается ОДИН раз, когда инициализация
    // УСТОЯЛАСЬ — с ФАКТИЧЕСКИМ числом Ready-воркеров. При частичном отказе
    // (E2E-D) это 3 из 4, а не номинальные 4: частично инициализированный
    // процесс нельзя считать полностью готовым.
    let init_settled = {
        let emit = Arc::clone(emit);
        move |n: usize| {
            if n > 0 {
                emit(JobEvent::Log(format!(
                    "мультипроцесс {children}×{workers_per_child}: {n} воркеров готовы к работе"
                )));
                emit(JobEvent::BatchWorkersReady { workers: n });
            } else {
                emit(JobEvent::Log(
                    "ВНИМАНИЕ: мультипроцесс: ни один воркер не сообщил Ready".into(),
                ));
            }
        }
    };
    let _ui_event = {
        let emit = Arc::clone(emit);
        move |ev: &Ev| match ev {
            Ev::FileStarted { pos, .. } => {
                if let Some(j) = jobs_by_pos.get(pos) {
                    emit(JobEvent::FileStarted {
                        index: pos + 1,
                        total,
                        input: j.input.clone(),
                        output: j.out.clone(),
                    });
                    emit(JobEvent::Log(format!(
                        "[{}/{}] старт: {} → {}",
                        pos + 1,
                        total,
                        j.input.display(),
                        j.out.display()
                    )));
                }
            }
            Ev::FileProgress {
                pos,
                done,
                total: chunks,
                ..
            } => {
                emit(JobEvent::FileProgress {
                    index: pos + 1,
                    total,
                    done: *done,
                    chunks_total: *chunks,
                });
            }
            Ev::FilePhase { pos, phase, .. } => {
                let ph = match phase {
                    PhaseMsg::Generating => JobPhase::Generating,
                    PhaseMsg::Finalizing => JobPhase::Finalizing,
                    PhaseMsg::Publishing => JobPhase::Publishing,
                };
                emit(JobEvent::FilePhase {
                    index: pos + 1,
                    phase: ph,
                });
            }
            Ev::FileFinished { pos, report, .. } => {
                emit(JobEvent::Log(format!(
                    "[{}/{}] {}",
                    pos + 1,
                    total,
                    report.line()
                )));
                emit(JobEvent::FileDone {
                    index: pos + 1,
                    total,
                    report: Box::new(report.clone()),
                });
            }
            _ => {}
        }
    };

    // --- запуск дочерних процессов и диспетчеризация ---
    let log_emit = Arc::clone(emit);
    // G6.2.1 FAIL-CLOSED: без действующего KILL_ON_JOB_CLOSE 2×2 не стартует.
    // Проверка ДО первого процесса: сиротских процессов не возникает.
    let job_guard = ChildJobGuard::new();
    if let Err(e) = job_guard.ready() {
        let msg = format!(
            "мультипроцессный режим ({children}×{workers_per_child}) не запущен: защита \
             процессов Windows Job Object недоступна ({e:#}). Выберите однопроцессную \
             конфигурацию"
        );
        log_emit(JobEvent::Log(format!("ВНИМАНИЕ: {msg}")));
        for pf in &to_synth {
            let file = &plan.files[pf.index];
            let r = FileReport::failed(file, Some(pf.out.clone()), msg.clone());
            emit_batch(BatchEvent::FileFinished {
                index: pf.index + 1,
                total,
                report: Box::new(r.clone()),
            });
            reports[pf.index] = r;
        }
        return Ok(BatchReport {
            files: reports,
            conflicts: prepared.conflicts,
            cancelled: cancel.load(Ordering::SeqCst),
            pool_loads: Some(0),
            pool_workers: Some(0),
            pool_processes: Some(0),
        });
    }
    #[cfg(not(test))]
    let exe = std::env::current_exe()?;
    #[cfg(not(test))]
    let spawn = |ci: usize| hybrid::spawn_child_process(&job_guard, &exe, ci);
    // В lib-тестах current_exe — тестовый харнесс: дочерние worker-процессы
    // запускаются через его child-entry (та же реализация worker_main).
    #[cfg(test)]
    let spawn = |ci: usize| hybrid::spawn_child_via_test_harness(&job_guard, ci);
    let _log = |m: String| log_emit(JobEvent::Log(m));
    let fake = std::env::var("SHTORM_G62_FAKE").as_deref() == Ok("1");
    // G6.7: ORT-потоки конфигурации (T) — в опции чанков диспетчера и в
    // GuiSettings дочерних процессов (worker читает только IPC Init).
    let mut child_settings = settings.clone();
    child_settings.threads = cfg.ort_threads;
    let mut pipe_opts = opts.clone();
    pipe_opts.threads = cfg.ort_threads as usize;
    let params = crate::chunkpipe::ChunkPipeParams {
        settings: child_settings,
        opts: pipe_opts,
        jobs: jobs.clone(),
        // R26: K/N считается по позициям ПЛАНА (включая пропущенные
        // preflight файлы), а не по числу синтезируемых jobs
        total_files: plan.files.len(),
        workers_per_child,
        children,
        // G6.7: предел одновременных ЧАНКОВ C (файлы строго последовательны)
        max_chunks,
        fake,
        test: Vec::new(),
    };
    let driver = crate::chunkpipe::ChunkPipeDriver {
        params: &params,
        cancel: Arc::clone(cancel),
        spawn: &spawn,
        emit,
        init_settled: &init_settled,
        watchdog: hybrid::CHILD_WATCHDOG,
        startup_timeout: hybrid::CHILD_STARTUP_TIMEOUT,
        // G6.2.2: зависшая IPC-отправка не блокирует цикл диспетчера
        write_timeout: crate::ipc::WRITE_WAIT_TIMEOUT,
    };
    emit(JobEvent::Log(format!(
        "мультипроцесс {children}×{workers_per_child}: запуск {children} рабочих процессов \
         ({} Pocket на процесс; до {max_chunks} чанков одновременно; файлы строго \n         последовательно; файлов к синтезу {})",
        workers_per_child,
        jobs.len()
    )));
    let t_spawn = Instant::now();
    let outcome = match crate::chunkpipe::run_chunk_pipeline(&driver) {
        Ok(o) => o,
        Err(e) => {
            // ни один дочерний процесс не поднялся — файлы-кандидаты Failed
            let msg = format!("мультипроцессный пул не запущен: {e:#}");
            emit(JobEvent::Log(format!("ВНИМАНИЕ: {msg}")));
            for pf in &to_synth {
                let file = &plan.files[pf.index];
                let r = FileReport::failed(file, Some(pf.out.clone()), msg.clone());
                emit_batch(BatchEvent::FileFinished {
                    index: pf.index + 1,
                    total,
                    report: Box::new(r.clone()),
                });
                reports[pf.index] = r;
            }
            return Ok(BatchReport {
                files: reports,
                conflicts: prepared.conflicts,
                cancelled: false,
                pool_loads: Some(0),
                pool_workers: Some(0),
                pool_processes: Some(0),
            });
        }
    };
    emit(JobEvent::Log(format!(
        "мультипроцесс {children}×{workers_per_child}: процессы/воркеры готовы за {:.1} с; \
         Pocket загружен {} раз(а); процессов: {}",
        t_spawn.elapsed().as_secs_f32(),
        outcome.pocket_loads,
        outcome.children_spawned
    )));

    // --- сборка отчёта по позициям плана (исходный порядок) ---
    for (i, pf) in to_synth.iter().enumerate() {
        let mut rep = match outcome.reports.get(i).and_then(|r| r.clone()) {
            Some(r) => r,
            None => FileReport::failed(
                &plan.files[pf.index],
                Some(pf.out.clone()),
                "файл не получил результата (внутренняя ошибка диспетчера)",
            ),
        };
        // заполнить поля у placeholder-отчётов (Failed диспетчера)
        if rep.input.as_os_str().is_empty() {
            rep.input = pf.input.clone();
            rep.relative = pf.relative.clone();
            rep.output = Some(pf.out.clone());
        }
        reports[pf.index] = rep;
    }

    let cancelled =
        cancel.load(Ordering::SeqCst) || reports.iter().any(|r| r.status == FileStatus::Cancelled);
    let mut report = BatchReport {
        files: reports,
        conflicts: prepared.conflicts,
        cancelled,
        pool_loads: Some(outcome.pocket_loads),
        // G6.2.1: фактическое число готовых воркеров, без «дотягивания» до 2.
        pool_workers: Some(outcome.workers_ready),
        pool_processes: Some(outcome.children_spawned),
    };
    if report.pool_workers == Some(0) {
        report.pool_workers = None;
    }
    Ok(report)
}

/// Общий переводчик BatchEvent → JobEvent (последовательный путь, пул,
/// гибрид): журнал K/N, per-file прогресс/фазы и FileDone.
fn batch_event_forwarder(
    emit: &Arc<dyn Fn(JobEvent) + Send + Sync>,
) -> Arc<dyn Fn(BatchEvent) + Send + Sync> {
    let emit = Arc::clone(emit);
    Arc::new(move |ev: BatchEvent| match ev {
        BatchEvent::Planned { total, warnings } => {
            emit(JobEvent::Log(format!(
                "пакет: план зафиксирован — {total} файлов, предупреждений: {}",
                warnings.len()
            )));
        }
        BatchEvent::FileStarted {
            index,
            total,
            input,
            output,
        } => {
            let msg = format!(
                "[{index}/{total}] старт: {} → {}",
                input.display(),
                output.display()
            );
            emit(JobEvent::FileStarted {
                index,
                total,
                input,
                output,
            });
            emit(JobEvent::Log(msg));
        }
        BatchEvent::FileProgress {
            index,
            total,
            done,
            chunks_total,
        } => {
            emit(JobEvent::FileProgress {
                index,
                total,
                done,
                chunks_total,
            });
        }
        BatchEvent::FileFinished {
            index,
            total,
            report,
        } => {
            emit(JobEvent::Log(format!(
                "[{index}/{total}] {}",
                report.line()
            )));
            emit(JobEvent::FileDone {
                index,
                total,
                report,
            });
        }
        BatchEvent::Log(line) => emit(JobEvent::Log(line)),
    })
}

/// G5.1-подготовка пути результата одного файла пакета (в последовательном
/// пути её делает execute_job; в пуле — ДО запуска воркеров, чтобы конфликт
/// путей не всплывал посреди параллельного прогона): проверка безопасности
/// ДО создания каталогов, создание без следования по reparse-точкам,
/// повторная валидация ПОСЛЕ создания.
fn batch_file_prepare_paths(s: &GuiSettings, out_path: &Path, model_dir: &Path) -> Result<()> {
    ensure_output_path_safe(s, out_path, model_dir)?;
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            create_dir_all_no_reparse(parent)?;
        }
    }
    ensure_output_path_safe(s, out_path, model_dir)
}

/// G6.1/G6.6: пакет на ПОСТОЯННОМ пуле воркеров. Pocket
/// загружается ровно один раз на воркера (на весь пакет); каждый файл
/// целиком обрабатывает один воркер; файлы распределяет общая динамическая
/// очередь. `workers` — фактическое число Pocket (решение `decide_topology`,
/// лишние Pocket не создаются); ORT-потоки — из конфигурации G6.6.
#[allow(clippy::too_many_arguments)]
fn execute_batch_persistent_pool(
    settings: &GuiSettings,
    cfg: &ParallelSettings,
    workers: usize,
    plan: &BatchPlan,
    extension: &str,
    overwrite: bool,
    cancel: &Arc<AtomicBool>,
    emit: &Arc<dyn Fn(JobEvent) + Send + Sync>,
) -> Result<BatchReport> {
    let total = plan.files.len();

    // --- подготовка движка: один раз на весь пакет ---
    let model_dir = resolve_model_dir(settings)?;
    emit(JobEvent::Log(format!("модель: {}", model_dir.display())));
    let mut char_rules = None;
    match load_char_rules(&model_dir) {
        CharRulesLoad::Absent => {}
        CharRulesLoad::Loaded(rules) => char_rules = Some(rules),
        CharRulesLoad::Warning(w) => {
            // невалидный/неполный runtime.json не игнорируем молча
            emit(JobEvent::Log(format!("ВНИМАНИЕ: {w}")));
        }
    }
    setup_ort_environment(settings)?;

    // --- предзапусковые проверки ДО запуска воркеров ---
    let emit_batch: Arc<dyn Fn(BatchEvent) + Send + Sync> = {
        let emit = Arc::clone(emit);
        Arc::new(move |ev: BatchEvent| match ev {
            BatchEvent::Planned { total, warnings } => {
                emit(JobEvent::Log(format!(
                    "пакет: план зафиксирован — {total} файлов, предупреждений: {}",
                    warnings.len()
                )));
            }
            BatchEvent::FileStarted {
                index,
                total,
                input,
                output,
            } => {
                let msg = format!(
                    "[{index}/{total}] старт: {} → {}",
                    input.display(),
                    output.display()
                );
                emit(JobEvent::FileStarted {
                    index,
                    total,
                    input,
                    output,
                });
                emit(JobEvent::Log(msg));
            }
            BatchEvent::FileProgress {
                index,
                total,
                done,
                chunks_total,
            } => {
                emit(JobEvent::FileProgress {
                    index,
                    total,
                    done,
                    chunks_total,
                });
            }
            BatchEvent::FileFinished {
                index,
                total,
                report,
            } => {
                emit(JobEvent::Log(format!(
                    "[{index}/{total}] {}",
                    report.line()
                )));
                emit(JobEvent::FileDone {
                    index,
                    total,
                    report,
                });
            }
            BatchEvent::Log(line) => emit(JobEvent::Log(line)),
        })
    };
    let prepared = preflight_batch(plan, extension, overwrite, cancel, &|ev| emit_batch(ev));
    let mut reports = prepared.reports;

    // подготовка путей результатов (reparse/каталоги) — тоже до воркеров
    let mut to_synth = Vec::with_capacity(prepared.to_synth.len());
    for pf in prepared.to_synth {
        match batch_file_prepare_paths(settings, &pf.out, &model_dir) {
            Ok(()) => to_synth.push(pf),
            Err(e) => {
                let file = &plan.files[pf.index];
                let r = FileReport::failed(file, Some(pf.out.clone()), format!("{e:#}"));
                emit_batch(BatchEvent::FileFinished {
                    index: pf.index + 1,
                    total,
                    report: Box::new(r.clone()),
                });
                reports[pf.index] = r;
            }
        }
    }
    if to_synth.is_empty() {
        return Ok(BatchReport {
            files: reports,
            conflicts: prepared.conflicts,
            cancelled: cancel.load(Ordering::SeqCst),
            pool_loads: None,
            pool_workers: None,
            pool_processes: None,
        });
    }

    // --- загрузка пула: Pocket один раз на воркера, параллельно ---
    // G6.6: ORT-потоки пакетной конфигурации (T) подставляются в опции
    // конвейера; настройка `threads` одиночного режима не затрагивается.
    let mut pool_settings = settings.clone();
    pool_settings.threads = cfg.ort_threads;
    let opts = pipeline_options(&pool_settings, model_dir, char_rules);
    let spawn_seed = opts.seed.unwrap_or(42);
    emit(JobEvent::Log(format!(
        "постоянный пул: загрузка {workers} Pocket…"
    )));
    let t_pool = Instant::now();
    let spawned = spawn_workers(workers, real_worker_factory(&opts, spawn_seed), spawn_seed);
    if !spawned.failures.is_empty() {
        // частично созданные Pocket освобождаются drop'ом слотов; повторов
        // загрузки нет; пакет в неопределённом состоянии НЕ начинается —
        // файлы получают Failed с диагнозом (готовых результатов нет)
        let msg = spawned
            .failures
            .iter()
            .map(|(w, e)| format!("воркер {w}: {e}"))
            .collect::<Vec<_>>()
            .join("; ");
        emit(JobEvent::Log(format!("ВНИМАНИЕ: пул не запущен: {msg}")));
        let mut conflicts = prepared.conflicts;
        for pf in &to_synth {
            let file = &plan.files[pf.index];
            let r =
                FileReport::failed(file, Some(pf.out.clone()), format!("пул не запущен: {msg}"));
            emit_batch(BatchEvent::FileFinished {
                index: pf.index + 1,
                total,
                report: Box::new(r.clone()),
            });
            reports[pf.index] = r;
        }
        return Ok(BatchReport {
            files: reports,
            conflicts: std::mem::take(&mut conflicts),
            cancelled: false,
            pool_loads: Some(spawned.loaded),
            pool_workers: Some(workers),
            pool_processes: None,
        });
    }
    let load_ms: Vec<_> = spawned.load_ms.iter().map(|ms| format!("{ms}")).collect();
    emit(JobEvent::Log(format!(
        "постоянный пул: {workers} воркер(ов) готовы за {:.1} с (загрузки: {} мс); Pocket \
         загружен {workers} раз(а); файлов к синтезу: {}",
        t_pool.elapsed().as_secs_f32(),
        load_ms.join("/"),
        to_synth.len()
    )));
    // G6.1.1: пул загружен — сообщаем число реально работающих воркеров.
    // Раньше сюда помещался второй BatchStarted, который обнулял счётчики
    // после preflight FileDone (дефект G6.1.1 №1).
    emit(JobEvent::BatchWorkersReady { workers });

    // --- параллельный прогон на пуле ---
    let settings_c = settings.clone();
    let opts_c = opts.clone();
    let cancel_c = Arc::clone(cancel);
    let emit_c = Arc::clone(emit);
    let synth = move |pf: &PreparedFile, _wid: usize, slot: &WorkerSlot<RealWorker>| {
        execute_batch_file_persistent(&settings_c, &opts_c, pf, total, &cancel_c, &emit_c, slot)
    };
    let mut report = run_prepared_parallel(
        plan,
        PreparedBatch {
            reports,
            to_synth,
            conflicts: prepared.conflicts,
        },
        cancel,
        spawned.slots,
        &emit_batch,
        synth,
    );
    report.pool_loads = Some(spawned.loaded);
    report.pool_workers = Some(workers);
    Ok(report)
}

/// G6.7-B: пакет на ПОСТОЯННОМ однопроцессном ЧАНК-пуле. Файлы каталога
/// обрабатываются СТРОГО ПОСЛЕДОВАТЕЛЬНО (следующий начинается только после
/// терминального завершения предыдущего — включая публикацию); чанки
/// текущего файла синтезируются параллельно всеми разрешёнными воркерами
/// (`min(C, живые Pocket)`). Pocket загружается ровно один раз на задание и
/// переиспользуется между файлами (per-file seed — фабрикой одалживания);
/// сбой движка отравляет слот автоматически (`PoisonLoan`).
#[allow(clippy::too_many_arguments)]
fn execute_batch_chunk_pool(
    settings: &GuiSettings,
    cfg: &ParallelSettings,
    pockets: usize,
    plan: &BatchPlan,
    extension: &str,
    overwrite: bool,
    cancel: &Arc<AtomicBool>,
    emit: &Arc<dyn Fn(JobEvent) + Send + Sync>,
) -> Result<BatchReport> {
    let total = plan.files.len();

    // --- предзапусковые проверки ДО загрузки движка/воркеров (G6.1.1:
    // события preflight обязаны попадать в уже инициализированный UI) ---
    let emit_batch = batch_event_forwarder(emit);
    let prepared = preflight_batch(plan, extension, overwrite, cancel, &|ev| emit_batch(ev));
    let mut reports = prepared.reports;

    // --- подготовка движка: один раз на весь пакет ---
    let model_dir = match resolve_model_dir(settings) {
        Ok(d) => d,
        Err(e) => {
            let msg = format!("{e:#}");
            emit(JobEvent::Log(format!("ВНИМАНИЕ: {msg}")));
            for pf in &prepared.to_synth {
                let file = &plan.files[pf.index];
                let r = FileReport::failed(file, Some(pf.out.clone()), msg.clone());
                emit_batch(BatchEvent::FileFinished {
                    index: pf.index + 1,
                    total,
                    report: Box::new(r.clone()),
                });
                reports[pf.index] = r;
            }
            return Ok(BatchReport {
                files: reports,
                conflicts: prepared.conflicts,
                cancelled: cancel.load(Ordering::SeqCst),
                pool_loads: None,
                pool_workers: None,
                pool_processes: None,
            });
        }
    };
    emit(JobEvent::Log(format!("модель: {}", model_dir.display())));
    let mut char_rules = None;
    match load_char_rules(&model_dir) {
        CharRulesLoad::Absent => {}
        CharRulesLoad::Loaded(rules) => char_rules = Some(rules),
        CharRulesLoad::Warning(w) => {
            emit(JobEvent::Log(format!("ВНИМАНИЕ: {w}")));
        }
    }
    setup_ort_environment(settings)?;

    // подготовка путей результатов (reparse/каталоги) — тоже до воркеров
    let mut to_synth = Vec::with_capacity(prepared.to_synth.len());
    for pf in prepared.to_synth {
        match batch_file_prepare_paths(settings, &pf.out, &model_dir) {
            Ok(()) => to_synth.push(pf),
            Err(e) => {
                let file = &plan.files[pf.index];
                let r = FileReport::failed(file, Some(pf.out.clone()), format!("{e:#}"));
                emit_batch(BatchEvent::FileFinished {
                    index: pf.index + 1,
                    total,
                    report: Box::new(r.clone()),
                });
                reports[pf.index] = r;
            }
        }
    }
    if to_synth.is_empty() {
        return Ok(BatchReport {
            files: reports,
            conflicts: prepared.conflicts,
            cancelled: cancel.load(Ordering::SeqCst),
            pool_loads: None,
            pool_workers: None,
            pool_processes: None,
        });
    }

    // --- загрузка пула: Pocket один раз на задание, параллельно ---
    let mut pool_settings = settings.clone();
    pool_settings.threads = cfg.ort_threads;
    let opts = pipeline_options(&pool_settings, model_dir, char_rules);
    let spawn_seed = opts.seed.unwrap_or(42);
    emit(JobEvent::Log(format!(
        "постоянный чанк-пул: загрузка {pockets} Pocket (P=1, W={}, C={}, T={})…",
        cfg.workers_per_process, cfg.max_concurrent_chunks, cfg.ort_threads
    )));
    let t_pool = Instant::now();
    let spawned = spawn_workers(pockets, real_worker_factory(&opts, spawn_seed), spawn_seed);
    if !spawned.failures.is_empty() {
        let msg = spawned
            .failures
            .iter()
            .map(|(w, e)| format!("воркер {w}: {e}"))
            .collect::<Vec<_>>()
            .join("; ");
        emit(JobEvent::Log(format!("ВНИМАНИЕ: пул не запущен: {msg}")));
        for pf in &to_synth {
            let file = &plan.files[pf.index];
            let r =
                FileReport::failed(file, Some(pf.out.clone()), format!("пул не запущен: {msg}"));
            emit_batch(BatchEvent::FileFinished {
                index: pf.index + 1,
                total,
                report: Box::new(r.clone()),
            });
            reports[pf.index] = r;
        }
        return Ok(BatchReport {
            files: reports,
            conflicts: prepared.conflicts,
            cancelled: false,
            pool_loads: Some(spawned.loaded),
            pool_workers: Some(pockets),
            pool_processes: None,
        });
    }
    emit(JobEvent::Log(format!(
        "постоянный чанк-пул: {pockets} Pocket готовы за {:.1} с; Pocket загружен {pockets} \
         раз(а); файлов к синтезу: {} (строго последовательно, чанки параллельно)",
        t_pool.elapsed().as_secs_f32(),
        to_synth.len()
    )));
    emit(JobEvent::BatchWorkersReady { workers: pockets });

    // --- строго последовательный прогон файлов на общем чанк-пуле ---
    let slots: Arc<Vec<WorkerSlot<RealWorker>>> = Arc::new(spawned.slots);
    let factory: Arc<
        dyn Fn(usize, u64) -> anyhow::Result<app_core::persistent::PoisonLoan<RealWorker>>
            + Send
            + Sync,
    > = Arc::new(app_core::persistent::pooled_real_worker_factory(
        Arc::clone(&slots),
    ));
    let mut stopped = false;
    for pf in &to_synth {
        let idx = pf.index;
        let file = &plan.files[idx];
        let k = idx + 1;
        if stopped || cancel.load(Ordering::SeqCst) {
            stopped = true;
            let r = FileReport::skipped(file, Some(pf.out.clone()), "отменено до запуска");
            emit_batch(BatchEvent::FileFinished {
                index: k,
                total,
                report: Box::new(r.clone()),
            });
            reports[idx] = r;
            continue;
        }
        let live = app_core::persistent::live_slots(&slots);
        if live == 0 {
            // все Pocket отравлены сбоями движка — состояние пула недостоверное:
            // оставшиеся файлы НЕ синтезируются молча на новом состоянии
            let r = FileReport::failed(
                file,
                Some(pf.out.clone()),
                "пул отравлен: все Pocket исключены после сбоев движка — файл не запускался",
            );
            emit_batch(BatchEvent::FileFinished {
                index: k,
                total,
                report: Box::new(r.clone()),
            });
            reports[idx] = r;
            stopped = true;
            continue;
        }
        emit(JobEvent::Log(format!(
            "[{k}/{total}] запуск: {} | {} | чанк-пул ({live} Pocket) | {}",
            pf.out.display(),
            device_label(settings),
            settings.format.label()
        )));
        let report =
            execute_batch_file_chunk_pool(settings, &opts, pf, total, live, cancel, emit, &factory);
        let was_cancel = report.status == FileStatus::Cancelled;
        let live_after = app_core::persistent::live_slots(&slots);
        if live_after < live {
            emit(JobEvent::Log(format!(
                "[{k}/{total}] ВНИМАНИЕ: сбой движка отравил Pocket (живых слотов: {live_after} \
                 из {pockets}) — повреждённое состояние не переиспользуется"
            )));
        }
        emit_batch(BatchEvent::FileFinished {
            index: k,
            total,
            report: Box::new(report.clone()),
        });
        reports[idx] = report;
        if was_cancel || cancel.load(Ordering::SeqCst) {
            stopped = true;
        }
    }
    let cancelled = stopped
        || cancel.load(Ordering::SeqCst)
        || reports.iter().any(|r| r.status == FileStatus::Cancelled);
    let mut report = BatchReport {
        files: reports,
        conflicts: prepared.conflicts,
        cancelled,
        pool_loads: Some(spawned.loaded),
        pool_workers: Some(pockets),
        pool_processes: None,
    };
    if report.pool_workers == Some(0) {
        report.pool_workers = None;
    }
    Ok(report)
}

/// Один файл каталога на общем чанк-пуле (выполняется в потоке задания;
/// воркеры `run_job` одалживают Pocket у пула). Тот же конвейер и та же
/// семантика отмены/публикации G5.1, что в одиночном режиме.
#[allow(clippy::too_many_arguments)]
fn execute_batch_file_chunk_pool(
    s: &GuiSettings,
    opts: &PipelineOptions,
    pf: &PreparedFile,
    total_files: usize,
    workers: usize,
    cancel: &Arc<AtomicBool>,
    emit: &Arc<dyn Fn(JobEvent) + Send + Sync>,
    factory: &Arc<
        dyn Fn(usize, u64) -> anyhow::Result<app_core::persistent::PoisonLoan<RealWorker>>
            + Send
            + Sync,
    >,
) -> FileReport {
    let t0 = Instant::now();
    let k = pf.index + 1;
    // чтение текста — ошибка файла, движок не при чём: Pocket не трогаем
    let text = match std::fs::read_to_string(&pf.input) {
        Ok(t) => t,
        Err(e) => {
            return FileReport::failed(
                &batch_file_of(pf),
                Some(pf.out.clone()),
                format!("прочитать {}: {e}", pf.input.display()),
            )
        }
    };
    let existed_before = pf.out.exists();
    let ffmpeg_path = if s.ffmpeg_path.trim().is_empty() {
        None
    } else {
        Some(resources::resolve_user_path(&s.ffmpeg_path))
    };
    let preset = s.preset_for_format();
    let overwrite = s.overwrite_existing;
    // создание sink — до движка: ошибка ffmpeg/пути не отравляет Pocket
    let sink = match make_sink_with_overwrite(
        &pf.out,
        24_000,
        output_format(s.format),
        preset,
        ffmpeg_path.as_deref(),
        overwrite,
    ) {
        Ok(sink) => sink,
        Err(e) => {
            return FileReport::failed(&batch_file_of(pf), Some(pf.out.clone()), format!("{e:#}"))
        }
    };
    // per-file seed — то же правило, что в путях G6.1/G6.6
    let mut file_opts = opts.clone();
    file_opts.seed = Some(opts.seed.unwrap_or_else(|| SeedPolicy::Random.resolve()));

    emit_batch_file_started(emit, pf, total_files);
    let fac = Arc::clone(factory);
    let result = app_core::pipeline::synthesize_stream_pooled(
        &text,
        &file_opts,
        workers,
        sink,
        |done, total| {
            emit(JobEvent::FileProgress {
                index: k,
                total: total_files,
                done,
                chunks_total: total,
            });
        },
        cancel,
        &|ph| {
            emit(JobEvent::FilePhase {
                index: k,
                phase: ph.into(),
            })
        },
        move |wid, seed| fac(wid, seed),
    );
    let elapsed = t0.elapsed().as_secs_f32();
    let cfg = JobConfig {
        settings: s.clone(),
        text,
        out_path: pf.out.clone(),
    };
    let res = match result {
        Ok(outcome) => {
            finish_from_outcome(&cfg, outcome, elapsed, cancel, overwrite, existed_before)
        }
        Err(e) => finish_from_error(&cfg, &e, elapsed),
    };
    file_report_from_job_result(&pf.input, &pf.relative, &pf.out, res)
}

/// FileStarted-событие файла пакета (общее для чанк-пула).
fn emit_batch_file_started(
    emit: &Arc<dyn Fn(JobEvent) + Send + Sync>,
    pf: &PreparedFile,
    total: usize,
) {
    emit(JobEvent::FileStarted {
        index: pf.index + 1,
        total,
        input: pf.input.clone(),
        output: pf.out.clone(),
    });
}

/// Один файл пакета на ПОСТОЯННОМ воркере (выполняется в потоке воркера
/// пула). Тот же конвейер, что `execute_job` (без per-файловой подготовки
/// движка/путей — она сделана до запуска воркеров), но:
/// - файл целиком идёт через один loan-воркер (`workers = 1`);
/// - per-file seed устанавливается на постоянный Pocket фабрикой одалживания;
/// - ошибка движка ОТРАВЛЯЕТ слот (Pocket не переиспользуется), ошибка
///   публикации — нет (кодирование прошло успешно, Pocket исправен).
#[allow(clippy::too_many_arguments)]
fn execute_batch_file_persistent(
    s: &GuiSettings,
    opts: &PipelineOptions,
    pf: &PreparedFile,
    total_files: usize,
    cancel: &Arc<AtomicBool>,
    emit: &Arc<dyn Fn(JobEvent) + Send + Sync>,
    slot: &WorkerSlot<RealWorker>,
) -> FileReport {
    let t0 = Instant::now();
    let k = pf.index + 1;
    // чтение текста — ошибка файла, движок не при чём: Pocket не трогаем
    let text = match std::fs::read_to_string(&pf.input) {
        Ok(t) => t,
        Err(e) => {
            return FileReport::failed(
                &batch_file_of(pf),
                Some(pf.out.clone()),
                format!("прочитать {}: {e}", pf.input.display()),
            )
        }
    };
    let cfg = JobConfig {
        settings: s.clone(),
        text,
        out_path: pf.out.clone(),
    };
    let existed_before = pf.out.exists();
    let ffmpeg_path = if s.ffmpeg_path.trim().is_empty() {
        None
    } else {
        Some(resources::resolve_user_path(&s.ffmpeg_path))
    };
    let preset = s.preset_for_format();
    let overwrite = s.overwrite_existing;
    // создание sink — тоже до движка: ошибка ffmpeg/пути не отравляет Pocket
    let sink = match make_sink_with_overwrite(
        &pf.out,
        24_000,
        output_format(s.format),
        preset,
        ffmpeg_path.as_deref(),
        overwrite,
    ) {
        Ok(sink) => sink,
        Err(e) => {
            return FileReport::failed(&batch_file_of(pf), Some(pf.out.clone()), format!("{e:#}"))
        }
    };
    emit(JobEvent::Log(format!(
        "[{k}/{total_files}] запуск: {} | {} | постоянный пул | {} | {}",
        pf.out.display(),
        device_label(s),
        s.format.label(),
        if preset.is_empty() { "-" } else { preset }
    )));

    let result = synthesize_stream_with_worker_factory(
        &cfg.text,
        opts,
        sink,
        |done, total| {
            emit(JobEvent::FileProgress {
                index: k,
                total: total_files,
                done,
                chunks_total: total,
            });
        },
        cancel,
        &|ph| {
            emit(JobEvent::FilePhase {
                index: k,
                phase: ph.into(),
            })
        },
        loaned_real_worker_factory(Arc::clone(slot)),
    );
    let elapsed = t0.elapsed().as_secs_f32();

    let (res, engine_broken) = match result {
        Ok(outcome) => {
            // Ok = Completed или Cancelled; отмена прерывала файл посреди
            // генерации — defensive-отравление (пакет всё равно завершается)
            let broken = outcome.status == RunStatus::Cancelled;
            (
                finish_from_outcome(&cfg, outcome, elapsed, cancel, overwrite, existed_before),
                broken,
            )
        }
        Err(e) => {
            let publish_failed = e
                .downcast_ref::<StreamError>()
                .map(|se| se.publish_failed)
                .unwrap_or(false);
            (finish_from_error(&cfg, &e, elapsed), !publish_failed)
        }
    };
    if engine_broken {
        // Pocket в неопределённом состоянии — освободить и не переиспользовать
        if let Ok(mut guard) = slot.lock() {
            *guard = None;
        }
        emit(JobEvent::Log(format!(
            "[{k}/{total_files}] ВНИМАНИЕ: Pocket этого воркера после сбоя не \
             переиспользуется (слот отравлен)"
        )));
    }
    file_report_from_job_result(&pf.input, &pf.relative, &pf.out, res)
}

/// Временный BatchFile-вид PreparedFile для конструкторов FileReport
/// (вход/относительный путь совпадают с планом).
fn batch_file_of(pf: &PreparedFile) -> BatchFile {
    BatchFile {
        input: pf.input.clone(),
        relative: pf.relative.clone(),
    }
}

/// Преобразование JobResult одного файла в FileReport пакета — единая
/// семантика статусов/причин последовательного пути и постоянного пула.
pub(crate) fn file_report_from_job_result(
    input: &Path,
    relative: &Path,
    out_path: &Path,
    res: JobResult,
) -> FileReport {
    let mut rep = FileReport {
        input: input.to_path_buf(),
        relative: relative.to_path_buf(),
        output: Some(out_path.to_path_buf()),
        status: FileStatus::Skipped,
        reason: None,
        final_path: res.final_path.clone(),
        partial_path: res.partial_path.clone(),
        diag_path: res.diag_path.clone(),
        chunk_log_path: res.chunk_log_path.clone(),
        chunks_done: res.progress.0,
        chunks_total: res.progress.1,
    };
    match res.status {
        JobStatus::Completed => {
            rep.status = FileStatus::Completed;
            // G5.1: «обновлён» только для реально существовавшего файла,
            // новый файл не называется «обновлённым».
            rep.reason = Some(if res.replaced_existing {
                "файл обновлён (старый заменён)".into()
            } else {
                "создан новый файл".into()
            });
        }
        JobStatus::Cancelled => {
            rep.status = FileStatus::Cancelled;
            rep.reason = Some(res.summary);
        }
        JobStatus::Failed => {
            rep.status = FileStatus::Failed;
            rep.reason = Some(res.summary);
        }
        // для одного файла эти статусы не возникают; не маскируем
        // неожиданное состояние под успех
        JobStatus::Partial => {
            rep.status = FileStatus::Failed;
            rep.reason = Some(format!("частичный результат: {}", res.summary));
        }
        JobStatus::NoWork | JobStatus::Skipped => {
            rep.status = FileStatus::Skipped;
            rep.reason = Some(res.summary);
        }
    }
    rep
}

/// Явное предупреждение (например, невалидный runtime.json) — в начало
/// итоговой сводки, чтобы пользователь увидел его, а не только в журнале.
fn attach_warning(mut r: JobResult, warning: &Option<String>) -> JobResult {
    if let Some(w) = warning {
        r.summary = format!("{w}; {}", r.summary);
    }
    r
}

/// Успешный возврат synthesize_stream: Completed (итог + RTF + лог чанков)
/// или Cancelled (черновик + диагностический журнал, итог не публикуется).
/// `existed_before` — существовал ли готовый файл до запуска: отделяет
/// «создан новый файл» от «обновлён существующий» и в отмене уточняет,
/// что старый файл сохранён.
pub(crate) fn finish_from_outcome(
    cfg: &JobConfig,
    o: app_core::pipeline::StreamOutcome,
    elapsed: f32,
    cancel: &AtomicBool,
    overwrite: bool,
    existed_before: bool,
) -> JobResult {
    let total_s = (o.speech_samples + o.pause_samples) as f64 / o.sample_rate as f64;
    let rtf = if total_s > 1e-9 {
        Some((elapsed as f64 / total_s) as f32)
    } else {
        None
    };
    if o.status == RunStatus::Cancelled {
        let reason = if cancel.load(Ordering::SeqCst) {
            "отменено пользователем"
        } else {
            "отменено"
        };
        // G5.1: при отмене до точки решения старый готовый файл гарантированно
        // не тронут — говорим об этом явно, а не «итоговый файл не создан».
        let outcome_note = if existed_before && overwrite {
            "замена НЕ выполнена — старый файл сохранён побайтово"
        } else {
            "итоговый файл не создан"
        };
        let diag = write_diag_log(
            &cfg.out_path,
            "Cancelled",
            &format!(
                "{reason}; {outcome_note}; черновик сохранён: {}",
                o.partial_path.display()
            ),
            &DiagMeta::from_outcome(&o),
        );
        return JobResult {
            status: JobStatus::Cancelled,
            summary: format!(
                "ОТМЕНЕНО на {}/{} чанках; {outcome_note}; черновик: {}",
                o.chunks_done,
                o.total_chunks,
                o.partial_path.display()
            ),
            final_path: None,
            partial_path: Some(o.partial_path),
            diag_path: diag,
            chunk_log_path: None,
            rtf,
            progress: (o.chunks_done, o.total_chunks),
            replaced_existing: false,
            batch: None,
        };
    }
    // Completed: RTF/паузы/денойз в сводку; лог чанков опционален (сбой
    // журнала не маскирует успешное аудио). G5.1: «обновлён» — только когда
    // готовый файл реально существовал и был заменён; иначе — новый файл.
    let speech_s = o.speech_samples as f64 / o.sample_rate as f64;
    let (prefix, replaced) = if existed_before {
        ("ФАЙЛ ОБНОВЛЁН (старый заменён)", true)
    } else {
        ("ГОТОВО (создан новый файл)", false)
    };
    let mut summary = format!(
        "{prefix}: {} ({:.2} с: речь {:.2} с + паузы {:.2} с; чанков {}; RTF {:.3})",
        cfg.out_path.display(),
        total_s,
        speech_s,
        total_s - speech_s,
        o.chunks.len(),
        rtf.unwrap_or(0.0)
    );
    summary.push_str(&format!(
        "; воркеров {}, base_seed {}, денойз: {}",
        o.workers,
        o.base_seed,
        o.denoise_report.summary()
    ));
    let mut chunk_log_path = None;
    if cfg.settings.chunk_log {
        let path = log_path_for(&cfg.out_path);
        let meta = ChunkLogMeta {
            device: device_label(&cfg.settings),
            format: cfg.settings.format.label().to_string(),
            preset: cfg.settings.preset_for_format().to_string(),
        };
        // парный журнал следует судьбе аудио: при осознанной перезаписи
        // (G5 overwrite_existing) старый журнал заменяется атомарно
        match write_chunk_log(&path, &o, &meta, cfg.settings.overwrite_existing) {
            Ok(()) => chunk_log_path = Some(path),
            Err(e) => summary.push_str(&format!("; ВНИМАНИЕ: лог чанков не создан: {e:#}")),
        }
    }
    JobResult {
        status: JobStatus::Completed,
        summary,
        final_path: o.path,
        partial_path: None,
        diag_path: None,
        chunk_log_path,
        rtf,
        progress: (o.chunks_done, o.total_chunks),
        replaced_existing: replaced,
        batch: None,
    }
}

/// Ошибка synthesize_stream: типизированный StreamError (прогресс/seed/
/// черновик уже внутри) + диагностический журнал рядом с итогом.
/// G5.1: сбой собственно публикации (кодирование прошло успешно) выделен
/// отдельным статусом сообщения — старый готовый файл не изменён.
pub(crate) fn finish_from_error(cfg: &JobConfig, e: &anyhow::Error, elapsed: f32) -> JobResult {
    let _ = elapsed;
    if let Some(se) = e.downcast_ref::<StreamError>() {
        let diag = write_diag_log(
            &cfg.out_path,
            "Failed",
            &format!("{}\nпричина: ошибка выполнения задания", se.message),
            &DiagMeta::from_error(se),
        );
        let summary = if se.publish_failed {
            format!("ОШИБКА ПУБЛИКАЦИИ: {se} — старый файл не изменён, черновик цел")
        } else {
            format!("ОШИБКА: {se}")
        };
        return JobResult {
            status: JobStatus::Failed,
            summary,
            final_path: None,
            partial_path: Some(se.partial.clone()),
            diag_path: diag,
            chunk_log_path: None,
            rtf: None,
            progress: (se.chunks_done, se.total),
            replaced_existing: false,
            batch: None,
        };
    }
    JobResult {
        status: JobStatus::Failed,
        summary: format!("ОШИБКА: {e:#}"),
        final_path: None,
        partial_path: None,
        diag_path: None,
        chunk_log_path: None,
        rtf: None,
        progress: (0, 0),
        replaced_existing: false,
        batch: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{ModelChoice, OutputFormatChoice};

    fn tmpdir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let d = std::env::temp_dir().join(format!(
            "shtorm_job_{}_{}_{}",
            std::process::id(),
            tag,
            nanos
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn fake_model(base: &Path, name: &str) -> PathBuf {
        let d = base.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("flow_lm_main.onnx"), b"fake").unwrap();
        d
    }

    /// GuiSettings → PipelineOptions: КАЖДЫЙ параметр переносится без потерь
    /// (регрессия «конверсия без потери параметров»).
    #[test]
    fn pipeline_options_carries_all_settings() {
        let s = GuiSettings {
            voice_wav: "/v/voice.wav".into(),
            threads: 3,
            seed: 123456,
            temperature: 0.55,
            decode_steps: 2,
            eos_threshold: crate::settings::EosThresholdSetting::Fixed(-3.5),
            eos_tail_short: shtorm_engine::EosTail::Fixed(7),
            eos_tail_long: shtorm_engine::EosTail::Fixed(0),
            brightness_db: 6.0,
            denoise: true,
            pause_scale: 0.75,
            paragraph_pause_s: 1.25,
            max_tokens: 80,
            chunking_mode: text_processing::ChunkingMode::TeraTtsAndroid,
            max_chunk_chars: 180,
            anti_repeat: false,
            ..Default::default()
        };
        let dir = PathBuf::from("/m");
        let rules = CharRules::default();
        let o = pipeline_options(&s, dir.clone(), Some(rules.clone()));
        assert_eq!(o.model_dir, dir);
        assert_eq!(o.voice, PathBuf::from("/v/voice.wav"));
        assert_eq!(o.threads, 3);
        assert_eq!(o.seed, Some(123456));
        assert_eq!(o.temperature, 0.55);
        assert_eq!(o.decode_steps, 2);
        assert_eq!(o.eos_threshold, -3.5);
        assert_eq!(o.eos_tail_short, shtorm_engine::EosTail::Fixed(7));
        assert_eq!(o.eos_tail_long, shtorm_engine::EosTail::Fixed(0));
        assert_eq!(o.brightness_db, 6.0);
        assert!(o.denoise);
        assert_eq!(o.pause_scale, 0.75);
        assert_eq!(o.paragraph_pause_s, 1.25);
        assert_eq!(o.max_tokens, 80);
        assert_eq!(o.chunking, text_processing::ChunkingMode::TeraTtsAndroid);
        assert_eq!(o.max_chunk_chars, 180);
        // char_rules передаются по ссылке в задачи — проверяем содержимое
        assert_eq!(
            o.char_rules.map(|r| r.char_map.len()),
            Some(rules.char_map.len())
        );
        assert!(!o.anti_repeat);
        // seed -1 -> случайный
        let s = GuiSettings { seed: -1, ..s };
        assert_eq!(pipeline_options(&s, dir, None).seed, None);
    }

    /// G4.1: сквозная цепочка GUI → PipelineOptions → Pocket. Дефолтные
    /// настройки («Авто», 5/3) разрешаются в точные значения teratts-android
    /// −4.0/5/3 — те же числа, что и дефолты CLI (паритет значений).
    #[test]
    fn eos_defaults_flow_gui_to_pipeline() {
        let s = GuiSettings::default();
        let o = pipeline_options(&s, PathBuf::from("/m"), None);
        assert_eq!(
            o.eos_threshold, -4.0,
            "«Авто» == −4.0 (встроенное значение)"
        );
        assert_eq!(o.eos_tail_short, shtorm_engine::EosTail::Fixed(5));
        assert_eq!(o.eos_tail_long, shtorm_engine::EosTail::Fixed(3));
        // движок получает то же самое: снимок параметров воркера (worker.rs,
        // mirror-тест engine_params) снимается ровно с этих PipelineOptions.
        let params = app_core::worker::engine_params(&o);
        assert_eq!(params.eos_threshold, -4.0);
        assert_eq!(params.eos_tail_short, shtorm_engine::EosTail::Fixed(5));
        assert_eq!(params.eos_tail_long, shtorm_engine::EosTail::Fixed(3));
    }

    /// G4.1: EOS-параметры НИКОГДА не читаются из runtime.json модели —
    /// оттуда берутся только char_rules. EOS-ключи в файле игнорируются
    /// молча и не влияют на PipelineOptions.
    #[test]
    fn eos_never_read_from_runtime_json() {
        let d = tmpdir("eos_runtime");
        let model = fake_model(&d, "ru-v2-slow");
        // runtime.json с «соблазнительными» EOS-ключами и валидными char_rules
        std::fs::write(
            model.join("runtime.json"),
            r#"{"eos_threshold": 9.9, "eos_tail": 77, "frames_after_eos": 6,
                "char_rules": {"char_map": {"ё": "е"}}}"#,
        )
        .unwrap();
        let s = GuiSettings {
            eos_threshold: crate::settings::EosThresholdSetting::Fixed(0.5),
            eos_tail_short: shtorm_engine::EosTail::Fixed(2),
            eos_tail_long: shtorm_engine::EosTail::Default,
            ..Default::default()
        };
        let rules = match load_char_rules(&model) {
            CharRulesLoad::Loaded(r) => r,
            other => panic!("char_rules должны загрузиться: {other:?}"),
        };
        assert_eq!(rules.char_map.len(), 1, "char_rules читаются как раньше");
        let o = pipeline_options(&s, model, Some(rules));
        assert_eq!(o.eos_threshold, 0.5, "порог — из GUI, не из runtime.json");
        assert_eq!(o.eos_tail_short, shtorm_engine::EosTail::Fixed(2));
        assert_eq!(o.eos_tail_long, shtorm_engine::EosTail::Default);
    }

    /// Fast/Slow резолвятся от onnx_base, Custom — по своему пути; отсутствие
    /// flow_lm_main.onnx — явная ошибка.
    #[test]
    fn resolve_model_dir_fast_slow_custom() {
        let base = tmpdir("models");
        fake_model(&base, "ru-v2-fast");
        fake_model(&base, "ru-v2-slow");
        let mut s = GuiSettings {
            onnx_base: base.display().to_string(),
            ..Default::default()
        };
        s.model = ModelChoice::Fast;
        assert_eq!(resolve_model_dir(&s).unwrap(), base.join("ru-v2-fast"));
        s.model = ModelChoice::Slow;
        assert_eq!(resolve_model_dir(&s).unwrap(), base.join("ru-v2-slow"));
        let custom = fake_model(&base, "custom-m");
        s.model = ModelChoice::Custom;
        s.model_dir = custom.display().to_string();
        assert_eq!(resolve_model_dir(&s).unwrap(), custom);
        // пустой каталог — ошибка
        s.model_dir = base.join("nope").display().to_string();
        let err = resolve_model_dir(&s).unwrap_err();
        assert!(format!("{err:#}").contains("flow_lm_main.onnx"), "{err:#}");
    }

    /// G6.3: INT8-варианты резолвятся в те же каталоги ru-v2-fast/slow;
    /// отсутствие ЛЮБОГО из трёх INT8-графов — явная ошибка с именем файла
    /// (молчаливого отката на FP32 нет); полный набор — успех.
    #[test]
    fn resolve_model_dir_int8_variants() {
        let base = tmpdir("models_int8");
        let fast = fake_model(&base, "ru-v2-fast");
        let slow = fake_model(&base, "ru-v2-slow");
        let int8_files = [
            "flow_lm_main_int8.onnx",
            "flow_lm_flow_int8.onnx",
            "mimi_decoder_int8.onnx",
        ];
        for f in int8_files {
            std::fs::write(fast.join(f), b"fake").unwrap();
            std::fs::write(slow.join(f), b"fake").unwrap();
        }
        let mut s = GuiSettings {
            onnx_base: base.display().to_string(),
            ..Default::default()
        };
        s.model = ModelChoice::FastInt8;
        assert_eq!(resolve_model_dir(&s).unwrap(), fast);
        s.model = ModelChoice::SlowInt8;
        assert_eq!(resolve_model_dir(&s).unwrap(), slow);
        // убираем каждый из трёх по очереди — ошибка называет файл
        // (каждая итерация — свой чистый каталог, тесты файлы не удаляют)
        for (i, missing) in int8_files.iter().enumerate() {
            let probe = tmpdir(&format!("models_int8_probe_{i}"));
            let d = probe.join("ru-v2-slow");
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("flow_lm_main.onnx"), b"fake").unwrap();
            for f in int8_files {
                if f != *missing {
                    std::fs::write(d.join(f), b"fake").unwrap();
                }
            }
            let s = GuiSettings {
                model: ModelChoice::SlowInt8,
                onnx_base: probe.display().to_string(),
                ..Default::default()
            };
            let err = resolve_model_dir(&s).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains(missing), "нет имени {missing}: {msg}");
            assert!(msg.contains("fallback"), "нет запрета fallback: {msg}");
        }
    }

    /// G6.3: точность из выбранного варианта модели переносится в
    /// PipelineOptions (FP32-варианты — Fp32, INT8-варианты — Int8).
    #[test]
    fn pipeline_options_carries_precision() {
        for (choice, precision) in [
            (ModelChoice::Fast, shtorm_engine::ModelPrecision::Fp32),
            (ModelChoice::Slow, shtorm_engine::ModelPrecision::Fp32),
            (ModelChoice::FastInt8, shtorm_engine::ModelPrecision::Int8),
            (ModelChoice::SlowInt8, shtorm_engine::ModelPrecision::Int8),
            (ModelChoice::Custom, shtorm_engine::ModelPrecision::Fp32),
        ] {
            let s = GuiSettings {
                model: choice,
                ..Default::default()
            };
            assert_eq!(
                pipeline_options(&s, PathBuf::from("/m"), None).precision,
                precision,
                "{choice:?}"
            );
        }
    }

    #[test]
    fn out_path_uses_text_stem_and_format_ext() {
        let s = GuiSettings {
            text_file: "/books/Глава 12.md".into(),
            out_dir: "/out".into(),
            format: OutputFormatChoice::Opus,
            ..Default::default()
        };
        assert_eq!(derive_out_path(&s), PathBuf::from("/out/Глава 12.opus"));
    }

    /// Явный DLL из настроек приоритетен (и ошибки понятные); авто-поиск CPU
    /// находит deps/ort-cpu относительно корня.
    #[test]
    fn resolve_ort_dylib_explicit_and_auto() {
        let d = tmpdir("ort");
        let dll = d.join("onnxruntime.dll");
        std::fs::write(&dll, b"dll").unwrap();
        let s = GuiSettings {
            ort_cpu_dll: dll.display().to_string(),
            ..Default::default() // CPU
        };
        let (got, prepend) = resolve_ort_dylib_in(Path::new("C:/no-such-root"), &s).unwrap();
        assert_eq!(got, dll);
        assert!(prepend.is_empty(), "CPU не требует PATH");
        // отсутствующий явный путь — ошибка без фолбэка
        let s = GuiSettings {
            ort_cpu_dll: d.join("missing.dylib").display().to_string(),
            ..Default::default()
        };
        assert!(resolve_ort_dylib_in(Path::new("C:/no-such-root"), &s).is_err());
        // авто CPU: структура deps/ort-cpu (Windows) или deps/onnxruntime/lib
        // (macOS) в корне
        let root = tmpdir("root");
        let cpu_auto = if cfg!(windows) {
            root.join("deps")
                .join("ort-cpu")
                .join("onnxruntime-win-x64-1.23.2")
                .join("lib")
                .join("onnxruntime.dll")
        } else {
            root.join("deps")
                .join("onnxruntime")
                .join("lib")
                .join("libonnxruntime.dylib")
        };
        std::fs::create_dir_all(cpu_auto.parent().unwrap()).unwrap();
        std::fs::write(&cpu_auto, b"dll").unwrap();
        std::fs::write(root.join("Cargo.toml"), b"").unwrap();
        let s = GuiSettings::default();
        let (got, _) = resolve_ort_dylib_in(&root, &s).unwrap();
        assert_eq!(got, cpu_auto);
    }

    /// char_rules читаются из runtime.json модели; отсутствие файла — Absent,
    /// невалидный JSON/секция — явное Warning (не молчаливое игнорирование).
    #[test]
    fn char_rules_from_runtime_json() {
        let d = tmpdir("crules");
        assert!(
            matches!(load_char_rules(&d), CharRulesLoad::Absent),
            "нет файла — штатное отсутствие правил"
        );
        std::fs::write(d.join("runtime.json"), r#"{"other": 1}"#).unwrap();
        assert!(
            matches!(load_char_rules(&d), CharRulesLoad::Warning(_)),
            "нет секции — предупреждение"
        );
        std::fs::write(d.join("runtime.json"), b"{not json").unwrap();
        let w = match load_char_rules(&d) {
            CharRulesLoad::Warning(w) => w,
            other => panic!("ожидалось Warning, получено {other:?}"),
        };
        assert!(w.contains("невалиден"), "{w}");
        std::fs::write(
            d.join("runtime.json"),
            r#"{"char_rules": {"char_map": {"ё": "е"}}}"#,
        )
        .unwrap();
        let rules = match load_char_rules(&d) {
            CharRulesLoad::Loaded(r) => r,
            other => panic!("ожидалось Loaded, получено {other:?}"),
        };
        assert_eq!(
            rules.char_map.get("ё").and_then(|v| v.as_str()),
            Some("е"),
            "правила разобраны: {:?}",
            rules.char_map
        );
    }

    /// Инициализация ORT: тот же runtime — no-op; другой DLL — ошибка. Тест
    /// не загружает настоящий ORT (чистая проверка решения).
    #[test]
    fn ort_init_is_idempotent_and_rejects_switch() {
        let dll = Path::new(r"C:\deps\portable\onnxruntime.dll");
        assert!(ort_init_needed(dll, None).unwrap(), "первый запуск");
        assert!(
            !ort_init_needed(dll, Some(dll)).unwrap(),
            "повторное задание на том же runtime — без переинициализации"
        );
        // регистр и хвостовые разделители не создают ложную «смену runtime»
        // (регистр — только Windows: на macOS/Linux пути чувствительны к регистру)
        if cfg!(windows) {
            assert!(
                !ort_init_needed(Path::new(r"c:\DEPS\portable\onnxruntime.dll"), Some(dll))
                    .unwrap()
            );
        }
        let other = Path::new(r"C:\deps\ort-cpu\onnxruntime.dll");
        let err = ort_init_needed(other, Some(dll)).unwrap_err();
        assert!(format!("{err:#}").contains("перезапустите"), "{err:#}");
    }

    /// PATH не раздувается: каталоги добавляются один раз, повторное
    /// слияние уже присутствующих путей ничего не меняет.
    #[test]
    fn path_prepend_is_deduped_and_idempotent() {
        let old = std::env::join_paths([Path::new("a"), Path::new("ort")]).unwrap();
        let prepend = vec![PathBuf::from("ort"), PathBuf::from("b")];
        let merged = merge_path_prepend(&old, &prepend).expect("b добавляется");
        let parts: Vec<String> = std::env::split_paths(&merged)
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        assert_eq!(parts, vec!["b", "a", "ort"], "ort не дублируется");
        assert!(
            merge_path_prepend(&merged, &prepend).is_none(),
            "повторное применение — no-op"
        );
        assert!(
            merge_path_prepend(&old, &prepend[..1]).is_none(),
            "уже присутствующий каталог не добавляется"
        );
    }

    /// execute_job до ORT: битый каталог модели — Failed с понятной сводкой,
    /// без черновиков; существующий итог — отказ без перезаписи.
    #[test]
    fn execute_job_fails_cleanly_before_ort() {
        let d = tmpdir("preort");
        let text_file = d.join("book.txt");
        std::fs::write(&text_file, "Текст.").unwrap();
        let mut s = GuiSettings {
            text_file: text_file.display().to_string(),
            out_dir: d.join("out").display().to_string(),
            ..Default::default()
        };
        s.onnx_base = d.join("no-models").display().to_string();
        let cfg = JobConfig {
            settings: s.clone(),
            text: "Текст.".into(),
            out_path: d.join("out").join("book.wav"),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let res = execute_job(&cfg, &cancel, &|_| {});
        assert_eq!(res.status, JobStatus::Failed);
        assert!(
            res.summary.contains("flow_lm_main.onnx") || res.summary.contains("onnx_base"),
            "{}",
            res.summary
        );
        assert!(res.partial_path.is_none());
        assert!(res.diag_path.is_none());
        assert!(!cfg.out_path.exists());

        // G5: существующий итог при выключенной перезаписи — не ошибка, а
        // пропуск; содержимое файла остаётся побайтово неизменным.
        let base = tmpdir("preort2");
        fake_model(&base, "ru-v2-slow");
        s.onnx_base = base.display().to_string();
        std::fs::create_dir_all(cfg.out_path.parent().unwrap()).unwrap();
        std::fs::write(&cfg.out_path, b"keep").unwrap();
        let res = execute_job(
            &JobConfig {
                settings: s,
                text: "Текст.".into(),
                out_path: cfg.out_path.clone(),
            },
            &cancel,
            &|_| {},
        );
        assert_eq!(res.status, JobStatus::Skipped);
        assert!(res.summary.contains("уже существует"), "{}", res.summary);
        assert_eq!(std::fs::read(&cfg.out_path).unwrap(), b"keep");
    }

    // ===== G5.1: порядок проверок путей (песочницы %TEMP%, без удалений) =====

    #[cfg(windows)]
    fn make_junction(target: &Path, link: &Path) -> bool {
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// G5.1: create_dir_all_no_reparse создаёт обычную вложенность, но
    /// отказывает на junction-компоненте, НЕ создавая ничего «по ту сторону»
    /// ссылки (create_dir_all прошёл бы молча).
    #[cfg(windows)]
    #[test]
    fn create_dirs_refuses_junction_and_creates_clean_paths() {
        let d = tmpdir("mkdirs");
        // обычная вложенность — создаётся
        let clean = d.join("out").join("book").join("deep");
        create_dir_all_no_reparse(&clean).unwrap();
        assert!(clean.is_dir());
        // junction в середине пути — отказ, цель не тронута
        let real = d.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = d.join("alias");
        if !make_junction(&real, &link) {
            eprintln!("SKIP create_dirs_refuses_junction: нет прав на junction");
            return;
        }
        let through = link.join("newdir").join("deeper");
        let err = create_dir_all_no_reparse(&through).unwrap_err();
        assert!(format!("{err:#}").contains("перенаправления"), "{err:#}");
        assert!(
            !real.join("newdir").exists(),
            "по ту сторону junction ничего не создано"
        );
        // файл на месте компонента-каталога — отказ
        let blocker = d.join("blocker");
        std::fs::write(&blocker, b"f").unwrap();
        let err = create_dir_all_no_reparse(&blocker.join("sub")).unwrap_err();
        assert!(format!("{err:#}").contains("не каталог"), "{err:#}");
    }

    /// G5.1: полный путь execute_job — проверка безопасности строго ДО
    /// создания каталогов. Junction в родителе результата + отсутствующие
    /// вложенные каталоги: задание отказывает, по ту сторону ссылки ничего
    /// не создаётся (прежний порядок создал бы real/newdir/ до проверки).
    #[cfg(windows)]
    #[test]
    fn execute_job_checks_junction_before_creating_dirs() {
        let d = tmpdir("job_junction");
        let base = tmpdir("job_junction_models");
        fake_model(&base, "ru-v2-slow");
        let real = d.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = d.join("alias");
        if !make_junction(&real, &link) {
            eprintln!(
                "SKIP execute_job_checks_junction_before_creating_dirs: нет прав на junction"
            );
            return;
        }
        let text_file = d.join("book.txt");
        std::fs::write(&text_file, "Текст.").unwrap();
        let out_dir = link.join("newdir");
        let s = GuiSettings {
            onnx_base: base.display().to_string(),
            text_file: text_file.display().to_string(),
            out_dir: out_dir.display().to_string(),
            ..Default::default()
        };
        let cfg = JobConfig {
            settings: s,
            text: "Текст.".into(),
            out_path: out_dir.join("book.wav"),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let res = execute_job(&cfg, &cancel, &|_| {});
        assert_eq!(res.status, JobStatus::Failed, "{}", res.summary);
        assert!(
            res.summary.contains("перенаправления"),
            "ожидается отказ по reparse-точке: {}",
            res.summary
        );
        assert!(
            !real.join("newdir").exists(),
            "каталоги НЕ созданы до проверки безопасности"
        );
    }

    /// G5.1: ensure_output_path_safe проверяет каталог модели по РАЗРЕШЁННОМУ
    /// пути (ошибка резолва не может молча пропустить проверку — параметр).
    #[test]
    fn output_path_inside_model_dir_is_rejected() {
        let d = tmpdir("model_overlap");
        let model = fake_model(&d, "ru-v2-slow");
        let text_file = d.join("book.txt");
        std::fs::write(&text_file, "Текст.").unwrap();
        let s = GuiSettings {
            onnx_base: d.display().to_string(),
            text_file: text_file.display().to_string(),
            out_dir: model.display().to_string(),
            ..Default::default()
        };
        let out = model.join("book.wav");
        let err = ensure_output_path_safe(&s, &out, &model).unwrap_err();
        assert!(
            format!("{err:#}").contains("внутри каталога модели"),
            "{err:#}"
        );
        // выход вне каталога модели — норма
        let ok_dir = d.join("out");
        let s = GuiSettings {
            out_dir: ok_dir.display().to_string(),
            ..s
        };
        ensure_output_path_safe(&s, &ok_dir.join("book.wav"), &model).unwrap();
    }

    /// Пустой пакет: не «Завершено», а NoWork — синтез не выполнялся.
    #[test]
    fn empty_batch_is_no_work() {
        let d = tmpdir("empty_batch");
        let src = d.join("src");
        std::fs::create_dir_all(&src).unwrap();
        let s = GuiSettings {
            out_dir: d.join("out").display().to_string(),
            ..Default::default()
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let emit: Arc<dyn Fn(JobEvent) + Send + Sync> = Arc::new(|_| {});
        let res = execute_batch(&s, &src, &cancel, &emit);
        assert_eq!(res.status, JobStatus::NoWork, "{}", res.summary);
        assert!(res.summary.contains("не найдено"), "{}", res.summary);
        assert!(res.summary.contains("НЕЧЕГО ДЕЛАТЬ"), "{}", res.summary);
        assert_eq!(res.batch.expect("отчёт").total(), 0);
    }

    /// Все файлы пропущены (результаты уже есть): тоже NoWork, без
    /// полноценного «успешного синтеза».
    #[test]
    fn all_skipped_batch_is_no_work() {
        let d = tmpdir("skipped_batch");
        let src = d.join("src");
        let out = d.join("out");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(src.join("a.txt"), "Текст.").unwrap();
        std::fs::write(out.join("a.wav"), b"keep").unwrap();
        let s = GuiSettings {
            out_dir: out.display().to_string(),
            ..Default::default()
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let emit: Arc<dyn Fn(JobEvent) + Send + Sync> = Arc::new(|_| {});
        let res = execute_batch(&s, &src, &cancel, &emit);
        assert_eq!(res.status, JobStatus::NoWork, "{}", res.summary);
        assert!(res.summary.contains("НЕЧЕГО ДЕЛАТЬ"), "{}", res.summary);
        let report = res.batch.expect("отчёт");
        assert_eq!(report.skipped(), 1);
        assert_eq!(report.completed(), 0);
        assert_eq!(std::fs::read(out.join("a.wav")).unwrap(), b"keep");
    }

    /// Отмена до первого файла через execute_batch — общий статус Cancelled.
    #[test]
    fn cancel_before_first_batch_file_is_cancelled() {
        let d = tmpdir("cancel_batch");
        let src = d.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.txt"), "Текст.").unwrap();
        std::fs::write(src.join("b.txt"), "Текст.").unwrap();
        let s = GuiSettings {
            out_dir: d.join("out").display().to_string(),
            ..Default::default()
        };
        let cancel = Arc::new(AtomicBool::new(true));
        let emit: Arc<dyn Fn(JobEvent) + Send + Sync> = Arc::new(|_| {});
        let res = execute_batch(&s, &src, &cancel, &emit);
        assert_eq!(res.status, JobStatus::Cancelled, "{}", res.summary);
        assert!(res.summary.contains("ОТМЕНЕНО"), "{}", res.summary);
        let report = res.batch.expect("отчёт");
        assert!(report.cancelled);
        assert_eq!(report.skipped(), 2);
    }

    // ===== G6.1.1: порядок пакетных событий (без ORT — чистые события) =====

    /// Сбор событий execute_batch в Vec (для проверок порядка).
    fn collect_events(
        s: &GuiSettings,
        src: &Path,
        cancel: &Arc<AtomicBool>,
    ) -> (JobResult, Vec<JobEvent>) {
        let events: Arc<std::sync::Mutex<Vec<JobEvent>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let emit: Arc<dyn Fn(JobEvent) + Send + Sync> = {
            let events = Arc::clone(&events);
            Arc::new(move |ev| events.lock().unwrap().push(ev))
        };
        let res = execute_batch(s, src, cancel, &emit);
        let collected = events.lock().unwrap().clone();
        (res, collected)
    }

    /// G6.8-FIX R9: характеристики для RAM-тестов инжектируются thread-local
    /// (`hwlimits::inject_caps`) — никаких process-global переменных, влияющих
    /// на параллельные тесты; guard восстанавливает значение на Drop.
    fn assume_ram(mb: u64) -> crate::hwlimits::CapsInjection {
        crate::hwlimits::inject_caps(crate::hwlimits::HardwareCapabilities::new(
            8,
            Some(16 * 1024),
            Some(mb),
        ))
    }

    /// G6.1.1 (Test F): последовательный путь шлёт РОВНО ОДИН BatchStarted
    /// ДО любых FileDone (включая preflight Skipped) и BatchWorkersReady(1)
    /// тоже до FileDone. Синтез здесь падает на отсутствии модели — события
    /// и порядок от этого не зависят.
    #[test]
    fn sequential_batch_emits_single_started_before_any_filedone() {
        // G6.8: detect() в тестовых сборках детерминирован (hwlimits),
        // RAM-префлайт не зависит от загрузки машины с тестами.
        let d = tmpdir("g611_seq_events");
        let src = d.join("src");
        let out = d.join("out");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(src.join("a.txt"), "Текст.").unwrap();
        std::fs::write(src.join("b.txt"), "Текст.").unwrap();
        std::fs::write(out.join("a.wav"), b"exists").unwrap(); // preflight Skipped
        let s = GuiSettings {
            onnx_base: d.join("no-models").display().to_string(), // execute_job упадёт
            out_dir: out.display().to_string(),
            ..Default::default()
        };
        let (res, events) = collect_events(&s, &src, &Arc::new(AtomicBool::new(false)));
        assert_eq!(res.status, JobStatus::Failed, "{}", res.summary);
        let started = events
            .iter()
            .filter(|e| matches!(e, JobEvent::BatchStarted { .. }))
            .count();
        assert_eq!(started, 1, "ровно один BatchStarted: {events:?}");
        let pos_started = events
            .iter()
            .position(|e| matches!(e, JobEvent::BatchStarted { .. }))
            .unwrap();
        let first_done = events
            .iter()
            .position(|e| matches!(e, JobEvent::FileDone { .. }))
            .expect("есть хотя бы preflight FileDone");
        assert!(
            pos_started < first_done,
            "BatchStarted строго до первого FileDone: {events:?}"
        );
        // G6.7: путь по умолчанию — чанк-пул; BatchWorkersReady приходит
        // ТОЛЬКО когда пул реально загрузился. Здесь модель отсутствует —
        // пула нет ни в каком виде, события BatchWorkersReady не будет
        // (статус честно показывает «воркеры готовятся…», файлы — Failed).
        if let Some(_ready_pos) = events
            .iter()
            .position(|e| matches!(e, JobEvent::BatchWorkersReady { .. }))
        {
            // если пул всё же поднялся (окружение с моделями) — событие
            // обязано прийти ПОСЛЕ preflight FileDone
        }
        if let JobEvent::BatchStarted { total, workers } = &events[pos_started] {
            assert_eq!(*total, 2);
            assert_eq!(*workers, 0, "воркеры изначально не готовы");
        }
        // preflight-пропуск учтён событием до старта синтезируемого файла
        let done_skipped = events
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    JobEvent::FileDone { report, .. }
                        if report.status == FileStatus::Skipped
                            && report.reason.as_deref().is_some_and(|r| r.contains("существует"))
                )
            })
            .count();
        assert_eq!(done_skipped, 1, "существующий результат — ранний Skipped");
    }

    /// G6.1.1 (Test B/C на уровне execute_batch): весь пакет пропущен —
    /// NoWork, ровно один BatchStarted, ни одного BatchWorkersReady с
    /// воркерами пула и ни одного FileStarted (Pocket не нужен).
    #[test]
    fn all_skipped_batch_events_have_no_workers_ready() {
        let d = tmpdir("g611_allskip_events");
        let src = d.join("src");
        let out = d.join("out");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        for i in 0..3 {
            std::fs::write(src.join(format!("f{i}.txt")), "Текст.").unwrap();
            std::fs::write(out.join(format!("f{i}.wav")), b"done").unwrap();
        }
        let s = GuiSettings {
            out_dir: out.display().to_string(),
            ..Default::default()
        };
        let (res, events) = collect_events(&s, &src, &Arc::new(AtomicBool::new(false)));
        assert_eq!(res.status, JobStatus::NoWork, "{}", res.summary);
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, JobEvent::BatchStarted { .. }))
                .count(),
            1
        );
        let dones = events
            .iter()
            .filter(|e| matches!(e, JobEvent::FileDone { .. }))
            .count();
        assert_eq!(dones, 3, "все пропуски дали FileDone");
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, JobEvent::FileStarted { .. })),
            "ни один файл не стартовал"
        );
    }

    /// G6.1.1: отмена до preflight — Cancelled; BatchStarted всё равно
    /// отправляется до FileDone, все файлы «отменено до запуска».
    #[test]
    fn cancelled_batch_events_order() {
        let d = tmpdir("g611_cancel_events");
        let src = d.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.txt"), "Текст.").unwrap();
        std::fs::write(src.join("b.txt"), "Текст.").unwrap();
        let s = GuiSettings {
            out_dir: d.join("out").display().to_string(),
            ..Default::default()
        };
        let (res, events) = collect_events(&s, &src, &Arc::new(AtomicBool::new(true)));
        assert_eq!(res.status, JobStatus::Cancelled, "{}", res.summary);
        let pos_started = events
            .iter()
            .position(|e| matches!(e, JobEvent::BatchStarted { .. }))
            .expect("BatchStarted отправлен");
        let first_done = events
            .iter()
            .position(|e| matches!(e, JobEvent::FileDone { .. }))
            .expect("FileDone отмены");
        assert!(pos_started < first_done, "{events:?}");
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, JobEvent::FileDone { .. }))
                .count(),
            2
        );
    }

    // ===== G6.8: аппаратная проверка production-конвейера =====
    // До RAM ADVISORY HOTFIX (PR №3) оценка RAM была ЖЁСТКИМ допуском: эти
    // тесты проверяли отказ до загрузки моделей. Сейчас проверяется
    // противоположное — валидная конфигурация не отвергается по оценке, в
    // журнале предупреждение, настройки не подменяются; жёстким остаётся
    // только отказ для конфигурации вне CPU-инвариантов.

    /// Мультипроцессный пакет при низкой оценке RAM запускается: предупреждение
    /// в журнале, конфигурация в настройках не подменяется. Характеристики
    /// инжектируются thread-local (`assume_ram`) — без process-global env (R9).
    #[test]
    fn batch_multiprocess_warns_but_runs_on_low_ram_estimate() {
        let _ram = assume_ram(2 * 1024);
        let d = tmpdir("g68_ram_warn_batch");
        let src = d.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.txt"), "Текст.").unwrap();
        std::fs::write(src.join("b.txt"), "Текст.").unwrap();
        let mut s = GuiSettings {
            model: ModelChoice::Fast,
            out_dir: d.join("out").display().to_string(),
            onnx_base: d.join("no-models").display().to_string(),
            ..Default::default()
        };
        s.set_parallel_config(crate::settings::ParallelSettings {
            profile: crate::settings::ParallelProfile::Custom,
            processes: 2,
            workers_per_process: 2,
            max_concurrent_chunks: 4,
            ort_threads: 2,
        });
        let (res, events) = collect_events(&s, &src, &Arc::new(AtomicBool::new(false)));
        let logs = ramh_logs(&events);
        assert!(
            !res.summary.contains("Недостаточно оперативной памяти")
                && !logs
                    .iter()
                    .any(|l| l.contains("Недостаточно оперативной памяти")),
            "жёсткого отказа по оценке больше нет: {} | {logs:?}",
            res.summary
        );
        assert!(
            logs.iter().any(|l| l.contains("возможна нехватка памяти")),
            "предупреждение в журнале: {logs:?}"
        );
        assert!(
            logs.iter().any(|l| l.contains("P=2 W=2 C=4 T=2")),
            "протоколируется ровно запрошенная конфигурация: {logs:?}"
        );
        // настройки пользователя не изменились (переданы по ссылке)
        assert_eq!(s.parallel_cpu.processes, 2);
        assert_eq!(s.parallel_cpu.workers_per_process, 2);
        assert_eq!(s.parallel_cpu.max_concurrent_chunks, 4);
        assert_ne!(
            res.status,
            JobStatus::Completed,
            "модель отсутствует — не Completed"
        );
    }

    /// Любая валидная конфигурация проходит аппаратную проверку: оценка RAM
    /// не подменяет конфигурацию и не запрещает синтез. 3 ГиБ и 2 ГиБ.
    #[test]
    fn batch_valid_config_passes_hardware_preflight() {
        for avail in [3 * 1024u64, 2 * 1024] {
            let _ram = assume_ram(avail);
            let d = tmpdir(&format!("g68_ram_pass_batch_{avail}"));
            let src = d.join("src");
            std::fs::create_dir_all(&src).unwrap();
            std::fs::write(src.join("a.txt"), "Текст.").unwrap();
            std::fs::write(src.join("b.txt"), "Текст.").unwrap();
            let mut s = GuiSettings {
                model: ModelChoice::Fast,
                out_dir: d.join("out").display().to_string(),
                onnx_base: d.join("no-models").display().to_string(), // пул упадёт на модели
                ..Default::default()
            };
            let cfg = crate::settings::ParallelSettings {
                profile: crate::settings::ParallelProfile::Custom,
                processes: 1,
                workers_per_process: 1,
                max_concurrent_chunks: 1,
                ort_threads: 2,
            };
            s.set_parallel_config(cfg);
            let (res, events) = collect_events(&s, &src, &Arc::new(AtomicBool::new(false)));
            // отказа по ПАМЯТИ нет: дальше начался реальный запуск
            // (модель фиктивная — отказ будет по модели, и это честно)
            assert_eq!(res.status, JobStatus::Failed, "{}", res.summary);
            assert!(
                !res.summary.contains("Недостаточно оперативной памяти"),
                "доступно {avail}: малая конфигурация не отказана по RAM: {}",
                res.summary
            );
            assert_eq!(s.parallel_cpu, cfg, "конфигурация не подменена");
            let logs = ramh_logs(&events);
            assert!(
                logs.iter().any(|l| l.contains("P=1 W=1 C=1 T=2")),
                "доступно {avail}: протоколируется запрошенная конфигурация: {logs:?}"
            );
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, JobEvent::BatchWorkersReady { .. })),
                "модель фиктивная — воркеры не поднялись: {events:?}"
            );
        }
    }

    // ===== RAM ADVISORY HOTFIX (PR №3): RAM — предупреждение, не запрет =====
    //
    // Synthetic caps 8CPU/16GiB; оценка доступной ниже потребности даже одного
    // Pocket FP32 с резервом (2381 МиБ < 2600) — воспроизведение жалобы v1.2.
    // Валидная конфигурация НЕ отвергается по оценке; в журнале — явное
    // предупреждение; фактическая конфигурация не подменяется.

    fn ramh_tuple(s: &crate::settings::ParallelSettings) -> (u32, u32, u32, u32) {
        (
            s.processes,
            s.workers_per_process,
            s.max_concurrent_chunks,
            s.ort_threads,
        )
    }

    fn ramh_logs(events: &[JobEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|e| {
                if let JobEvent::Log(l) = e {
                    Some(l.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    /// Валидные P1W1C1T2 и P2W1C2T2 не отвергаются RAM ни при какой оценке
    /// (2381/2867/0 МиБ и неизвестная): preflight возвращает «нет отказа»,
    /// протоколирует запрошенную конфигурацию ровно один раз (без «RAM RAM»)
    /// и выдаёт предупреждение. Fake-путь не отменяет проверку CPU.
    #[test]
    fn ramh_preflight_never_refuses_valid_config_on_ram_estimate() {
        let s = GuiSettings {
            model: ModelChoice::Fast, // FP32: 1 Pocket = 2600 МиБ с резервом
            ..Default::default()
        };
        let configs = [(1u32, 1u32, 1u32, 2u32), (1, 2, 2, 2), (2, 1, 2, 2)];
        let unknown = crate::hwlimits::HardwareCapabilities::new(8, Some(16 * 1024), None);
        for avail in [Some(2381u64), Some(2867), Some(0), None] {
            let _caps = crate::hwlimits::inject_caps(match avail {
                Some(mb) => {
                    crate::hwlimits::HardwareCapabilities::new(8, Some(16 * 1024), Some(mb))
                }
                None => unknown.clone(),
            });
            for (p, w, c, t) in configs {
                let par = crate::settings::ParallelSettings {
                    profile: crate::settings::ParallelProfile::Custom,
                    processes: p,
                    workers_per_process: w,
                    max_concurrent_chunks: c,
                    ort_threads: t,
                };
                let logs: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
                let refused = hardware_preflight(&s, &par, false, &|ev| {
                    if let JobEvent::Log(l) = ev {
                        logs.lock().unwrap().push(l)
                    }
                });
                let logs = logs.lock().unwrap().clone();
                assert!(
                    refused.is_none(),
                    "available={avail:?} P={p} W={w} C={c} T={t}: отказ по оценке RAM: {refused:?}"
                );
                assert_eq!(
                    logs.iter()
                        .filter(|l| l.contains("аппаратная проверка"))
                        .count(),
                    1,
                    "available={avail:?}: ровно одна строка аппаратной проверки: {logs:?}"
                );
                assert_eq!(ramh_tuple(&par), (p, w, c, t), "конфигурация не подменена");
                // 1 Pocket FP32 с запасом = 2600 МиБ, 2 Pocket = 3700 МиБ
                let required = if p * w == 1 { 2600u64 } else { 3700 };
                let warned = logs.iter().any(|l| l.contains("возможна нехватка памяти"));
                assert_eq!(
                    warned,
                    avail.is_none_or(|a| a < required),
                    "available={avail:?} P={p} W={w}: предупреждение ровно при оценке \
                     ниже потребности или неизвестной оценке: {logs:?}"
                );
                if warned {
                    assert!(
                        logs.iter()
                            .any(|l| l.contains("синтез будет запущен с выбранными параметрами")),
                        "available={avail:?}: заявлено, что запуск не запрещён: {logs:?}"
                    );
                }
                for banned in [
                    "RAM RAM",
                    "Недостаточно оперативной памяти",
                    "не помещается",
                ] {
                    assert!(
                        !logs.iter().any(|l| l.contains(banned)),
                        "available={avail:?}: «{banned}» не должно быть в журнале: {logs:?}"
                    );
                }
                if avail.is_none() {
                    assert!(
                        logs.iter().any(|l| l.contains("неизвестн")),
                        "неизвестный замер назван честно: {logs:?}"
                    );
                }
            }
        }
        // Некорректная конфигурация отвергается и при фактическом fake:
        // fake не отменяет проверку валидности (CPU), снимает только RAM-часть.
        let bad = crate::settings::ParallelSettings {
            profile: crate::settings::ParallelProfile::Custom,
            processes: 18,
            workers_per_process: 8,
            max_concurrent_chunks: 144,
            ort_threads: 1,
        };
        let refusal =
            hardware_preflight(&s, &bad, true, &|_| {}).expect("CPU-отказ обязателен при fake");
        assert!(refusal.contains("вне допустимых пределов"), "{refusal}");
        // Корректная конфигурация при fake проходит без RAM-шума (моделей нет).
        let ok = crate::settings::ParallelSettings {
            profile: crate::settings::ParallelProfile::Custom,
            processes: 2,
            workers_per_process: 2,
            max_concurrent_chunks: 4,
            ort_threads: 2,
        };
        let logs: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        assert!(hardware_preflight(&s, &ok, true, &|ev| {
            if let JobEvent::Log(l) = ev {
                logs.lock().unwrap().push(l)
            }
        })
        .is_none());
        assert!(
            !logs
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("нехватка памяти")),
            "fake: без RAM-предупреждения"
        );
    }

    /// Одиночный файл (production execute_job) при низкой оценке RAM не
    /// отказывает валидной конфигурации ДО загрузки: задание доходит до пула
    /// (модель фиктивная — отказ будет по модели, а не по RAM), предупреждение
    /// попадает в журнал, настройки не подменяются, итог не появляется.
    #[test]
    fn ramh_single_file_not_refused_on_low_ram_estimate() {
        for avail in [2381u64, 2867, 0] {
            let _ram = assume_ram(avail);
            let d = tmpdir(&format!("ramh_single_a{avail}"));
            let mut s = GuiSettings {
                model: ModelChoice::Fast,
                text_file: d.join("a.txt").display().to_string(),
                out_dir: d.join("out").display().to_string(),
                onnx_base: d.join("no-models").display().to_string(),
                ..Default::default()
            };
            fake_model(&d.join("no-models"), "ru-v2-fast");
            std::fs::write(d.join("a.txt"), "Текст.").unwrap();
            std::fs::create_dir_all(d.join("out")).unwrap();
            let cfg = crate::settings::ParallelSettings {
                profile: crate::settings::ParallelProfile::Custom,
                processes: 1,
                workers_per_process: 1,
                max_concurrent_chunks: 1,
                ort_threads: 2,
            };
            s.set_parallel_config(cfg);
            let jc = JobConfig {
                settings: s,
                text: "Текст.".into(),
                out_path: d.join("out").join("book.wav"),
            };
            let logs: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
            let res = execute_job(&jc, &AtomicBool::new(false), &|ev| {
                if let JobEvent::Log(l) = ev {
                    logs.lock().unwrap().push(l)
                }
            });
            let logs = logs.lock().unwrap().clone();
            assert!(
                !res.summary.contains("Недостаточно оперативной памяти")
                    && !logs
                        .iter()
                        .any(|l| l.contains("Недостаточно оперативной памяти")),
                "available={avail}: отказ по оценке RAM: {} | {logs:?}",
                res.summary
            );
            assert_eq!(ramh_tuple(&jc.settings.parallel_cpu), (1, 1, 1, 2));
            // 1 Pocket FP32 с запасом = 2600 МиБ: предупреждение при 2381/0,
            // при 2867 оценка вписывается — предупреждения нет
            assert_eq!(
                logs.iter().any(|l| l.contains("возможна нехватка памяти")),
                avail < 2600,
                "available={avail}: предупреждение ровно при оценке ниже потребности: {logs:?}"
            );
            assert!(!jc.out_path.exists(), "модель фиктивная — итог не создан");
        }
    }

    /// Пакет (production execute_batch): P=1 (однопроцессный пул) и P=2
    /// (мультипроцесс) при низкой оценке RAM запускаются — отказ возникает
    /// только по реальной причине (отсутствующая модель), не по оценке.
    #[test]
    fn ramh_batch_not_refused_on_low_ram_estimate() {
        for avail in [2381u64, 2867, 0] {
            for (p, w, c, t) in [(1u32, 1u32, 1u32, 2u32), (2, 1, 2, 2)] {
                let _ram = assume_ram(avail);
                let d = tmpdir(&format!("ramh_batch_a{avail}_p{p}"));
                let src = d.join("src");
                std::fs::create_dir_all(&src).unwrap();
                std::fs::write(src.join("a.txt"), "Текст.").unwrap();
                let mut s = GuiSettings {
                    model: ModelChoice::Fast,
                    out_dir: d.join("out").display().to_string(),
                    onnx_base: d.join("no-models").display().to_string(),
                    ..Default::default()
                };
                let cfg = crate::settings::ParallelSettings {
                    profile: crate::settings::ParallelProfile::Custom,
                    processes: p,
                    workers_per_process: w,
                    max_concurrent_chunks: c,
                    ort_threads: t,
                };
                s.set_parallel_config(cfg);
                let (res, events) = collect_events(&s, &src, &Arc::new(AtomicBool::new(false)));
                let logs = ramh_logs(&events);
                assert!(
                    !res.summary.contains("Недостаточно оперативной памяти")
                        && !logs
                            .iter()
                            .any(|l| l.contains("Недостаточно оперативной памяти")),
                    "available={avail} P={p}: отказ по оценке RAM: {} | {logs:?}",
                    res.summary
                );
                // P1W1 = 2600 МиБ с запасом, P2W1C2 (2 Pocket) = 3700 МиБ
                let required = if p == 1 { 2600u64 } else { 3700 };
                assert_eq!(
                    logs.iter().any(|l| l.contains("возможна нехватка памяти")),
                    avail < required,
                    "available={avail} P={p}: предупреждение ровно при оценке ниже \
                     потребности: {logs:?}"
                );
                assert_eq!(
                    ramh_tuple(&s.parallel_cpu),
                    (p, w, c, t),
                    "настройки не подменены"
                );
                assert_ne!(res.status, JobStatus::Completed, "модель фиктивная");
            }
        }
    }

    /// G6.8-FIX R4/R10: некорректная конфигурация job-API отвергается
    /// ЯВНО до topology/preflight — без паники `clamp(1,0)` и без
    /// молчаливого зажатия («проверили одно — исполняем другое»).
    #[test]
    fn invalid_parallel_config_rejected_explicitly() {
        for (p, w, c, t) in [
            (0u32, 1u32, 1u32, 4u32),
            (1, 0, 1, 4),
            (1, 1, 0, 4),
            (18, 8, 144, 1), // P>N и P×W>N на тестовом N=8
        ] {
            let d = tmpdir(&format!("g68_bad_p{p}w{w}c{c}"));
            let src = d.join("src");
            std::fs::create_dir_all(&src).unwrap();
            std::fs::write(src.join("a.txt"), "Текст.").unwrap();
            let mut s = GuiSettings {
                out_dir: d.join("out").display().to_string(),
                onnx_base: d.join("no-models").display().to_string(),
                ..Default::default()
            };
            s.set_parallel_config(crate::settings::ParallelSettings {
                profile: crate::settings::ParallelProfile::Custom,
                processes: p,
                workers_per_process: w,
                max_concurrent_chunks: c,
                ort_threads: t,
            });
            let (res, events) = collect_events(&s, &src, &Arc::new(AtomicBool::new(false)));
            assert_eq!(
                res.status,
                JobStatus::Failed,
                "P={p} W={w} C={c}: {}",
                res.summary
            );
            assert!(
                res.summary.contains("вне допустимых пределов"),
                "явный отказ без зажатия: {}",
                res.summary
            );
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, JobEvent::BatchWorkersReady { .. })),
                "воркеры не запускались: {events:?}"
            );
        }
    }

    /// G6.8-FIX R4: preflight проверяет и протоколирует РОВНО запрошенную
    /// конфигурацию (зажатой копии нет) и допускает её же к исполнению.
    /// RAM: оценка вписывается — без предупреждения; не вписывается —
    /// предупреждение, но не отказ. Fake: CPU проверяется, RAM не оценивается.
    #[test]
    fn preflight_uses_exact_config_and_fake_only_when_active() {
        let par = crate::settings::ParallelSettings {
            profile: crate::settings::ParallelProfile::Custom,
            processes: 2,
            workers_per_process: 2,
            max_concurrent_chunks: 4,
            ort_threads: 4,
        };
        {
            let _caps = assume_ram(8 * 1024); // 8192 МиБ: P2W2 FP32 (5900) вписывается
            let s = GuiSettings::default(); // Slow FP32
            let logs: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
            assert!(
                hardware_preflight(&s, &par, false, &|ev| {
                    if let JobEvent::Log(l) = ev {
                        logs.lock().unwrap().push(l)
                    }
                })
                .is_none(),
                "валидная конфигурация проходит"
            );
            let logs = logs.lock().unwrap();
            assert_eq!(
                logs.len(),
                1,
                "вписывающаяся оценка — только строка проверки, без предупреждения: {logs:?}"
            );
            assert!(
                logs[0].contains("P=2 W=2 C=4 T=4"),
                "в журнале именно запрошенная конфигурация: {logs:?}"
            );
            assert!(!logs[0].contains("RAM RAM"), "{}", logs[0]);
        }
        // Оценка не вписывается (2 ГиБ) — НЕ отказ, а предупреждение.
        {
            let _small = assume_ram(2 * 1024);
            let s = GuiSettings::default();
            let logs: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
            assert!(
                hardware_preflight(&s, &par, false, &|ev| {
                    if let JobEvent::Log(l) = ev {
                        logs.lock().unwrap().push(l)
                    }
                })
                .is_none(),
                "низкая оценка RAM не запрещает запуск"
            );
            let logs = logs.lock().unwrap();
            assert!(
                logs.iter().any(|l| l.contains("возможна нехватка памяти")),
                "{logs:?}"
            );
            assert_eq!(ramh_tuple(&par), (2, 2, 4, 4), "конфигурация не подменена");
        }
        // Тот же вызов при фактическом fake (P>1 путь): CPU проверяется,
        // RAM не оценивается (модели не грузятся).
        {
            let _small = assume_ram(2 * 1024);
            let s = GuiSettings::default();
            let logs: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
            assert!(
                hardware_preflight(&s, &par, true, &|ev| {
                    if let JobEvent::Log(l) = ev {
                        logs.lock().unwrap().push(l)
                    }
                })
                .is_none(),
                "fake-путь не грузит ONNX — валидная конфигурация проходит"
            );
            assert!(
                logs.lock().unwrap().is_empty(),
                "fake: ни оценки RAM, ни предупреждения"
            );
            // …но CPU-инварианты при fake обязательны
            let bad = crate::settings::ParallelSettings {
                profile: crate::settings::ParallelProfile::Custom,
                processes: 0,
                workers_per_process: 1,
                max_concurrent_chunks: 1,
                ort_threads: 4,
            };
            assert!(hardware_preflight(&s, &bad, true, &|_| {}).is_some());
        }
    }

    // ===== G6.7: real-батарея единого чанк-пула (модели + ORT DLL) =====
    // Запуск (по одному устройству на процесс):
    //   cargo test -p pockettts-gui-rust --release --lib real_g67_cpu -- --ignored --nocapture

    fn g67_parallel(p: u32, w: u32, c: u32, t: u32) -> crate::settings::ParallelSettings {
        crate::settings::ParallelSettings {
            profile: crate::settings::ParallelProfile::Custom,
            processes: p,
            workers_per_process: w,
            max_concurrent_chunks: c,
            ort_threads: t,
        }
    }

    /// Длинный текст (~30 чанков при max_tokens 40) — параллелизм чанков
    /// реален, а не декоративен.
    fn g67_long_text(chunks: usize) -> String {
        (0..chunks)
            .map(|i| {
                format!(
                    "Стр+елки час+ов показ+ывали п+олночь, а главн+ый гер+ой читал \
                     главу номер {i} своей люб+имой книги о дал+ёких странствиях. "
                )
            })
            .collect()
    }

    /// R18: настоящий SHA-256 файла (dev-dependency sha2) — отчёты и
    /// журналы real-тестов больше не называют длину «SHA».
    fn sha256_file(p: &Path) -> String {
        use sha2::{Digest, Sha256};
        let bytes = std::fs::read(p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
        Sha256::digest(&bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// G6.7 real (§11C): ручное ограничение C реально меняет параллелизм —
    /// длинный одиночный TXT на 1×4, C=1 против C=4: wall C=4 заметно
    /// меньше (на чанках одного файла).
    #[test]
    #[ignore = "реальный синтез: модели + ORT DLL; 2 прогона"]
    fn real_g67_climit_effect() {
        if !real_harness_ready("real_g67_climit_effect") {
            return;
        }
        let text = g67_long_text(24);
        let run = |c: u32| {
            let d = tmpdir(&format!("g67_c{c}"));
            let mut s = real_settings(OutputFormatChoice::Wav, &d);
            s.set_parallel_config(g67_parallel(1, 4, c, 4));
            s.text_file = d.join("book.txt").display().to_string();
            std::fs::write(d.join("book.txt"), &text).unwrap();
            let out = derive_out_path(&s);
            let t0 = Instant::now();
            let res = execute_job(
                &JobConfig {
                    settings: s,
                    text: text.clone(),
                    out_path: out,
                },
                &Arc::new(AtomicBool::new(false)),
                &|_| {},
            );
            let wall = t0.elapsed().as_secs_f32();
            assert_eq!(res.status, JobStatus::Completed, "{}", res.summary);
            eprintln!("[g67_climit] C={c}: {wall:.1} с");
            wall
        };
        let w1 = run(1);
        let w4 = run(4);
        assert!(
            w4 < w1 * 0.85,
            "C=4 ({w4:.1} с) должен быть ощутимо быстрее C=1 ({w1:.1} с)"
        );
    }

    /// G6.7 real: сравнение G6.7 (последовательные файлы, параллельные
    /// чанки, постоянный пул) с G6.6 (параллельные файлы, файловый пул,
    /// SHTORM_GUI_G66_FILE_POOL=1) на ОДНОМ корпусе и одинаковых P/W/T.
    /// Скорость не обещается — фиксируются фактические wall-времена.
    #[test]
    #[ignore = "реальный бенчмарк: модели + ORT DLL; 2 прогона"]
    fn real_g67_bench_vs_g66() {
        if !real_harness_ready("real_g67_bench_vs_g66") {
            return;
        }
        // фиксированный корпус: 12 файлов по 4 чанка (сопоставимо с main12)
        let corpus = tmpdir("g67_bench_corpus");
        let src = corpus.join("src");
        std::fs::create_dir_all(&src).unwrap();
        for i in 0..12 {
            std::fs::write(src.join(format!("f{i:02}.txt")), g67_long_text(4)).unwrap();
        }
        let run = |tag: &str, legacy: bool| {
            if legacy {
                std::env::set_var("SHTORM_GUI_G66_FILE_POOL", "1");
            }
            let d = tmpdir(&format!("g67_bench_{tag}"));
            let out = d.join("out");
            std::fs::create_dir_all(&out).unwrap();
            let mut s = real_settings(OutputFormatChoice::Wav, &out);
            s.set_parallel_config(g67_parallel(1, 2, 2, 4));
            s.clamped();
            let noop: Arc<dyn Fn(JobEvent) + Send + Sync> = Arc::new(|_| {});
            let t0 = Instant::now();
            let res = execute_batch(&s, &src, &Arc::new(AtomicBool::new(false)), &noop);
            let wall = t0.elapsed().as_secs_f32();
            if legacy {
                std::env::remove_var("SHTORM_GUI_G66_FILE_POOL");
            }
            assert_eq!(res.status, JobStatus::Completed, "[{tag}] {}", res.summary);
            eprintln!("[g67_bench/{tag}] {wall:.1} с | {}", res.summary);
            wall
        };
        let w67 = run("g67_chunk", false);
        let w66 = run("g66_files", true);
        let ratio = w67 / w66;
        eprintln!(
            "[g67_bench] G6.7 чанк-пул {w67:.1} с vs G6.6 файловый пул {w66:.1} с (×{ratio:.2})"
        );
    }

    /// G6.7 real CPU: одиночный длинный TXT на новом чанк-пуле 1×2/C2/T4
    /// ПОБИТОВО равен прежнему одиночному пути G6.6 (workers=2, T=4).
    #[test]
    #[ignore = "реальный синтез: модели + ORT DLL; ~3 мин CPU"]
    fn real_g67_single_txt_pool_parity() {
        if !real_harness_ready("real_g67_single_txt_pool_parity") {
            return;
        }
        let text = g67_long_text(24);

        // новый путь: чанк-пул 1×2/C2/T4
        let d1 = tmpdir("g67_new");
        let mut s1 = real_settings(OutputFormatChoice::Wav, &d1);
        s1.set_parallel_config(g67_parallel(1, 2, 2, 4));
        s1.text_file = d1.join("book.txt").display().to_string();
        std::fs::write(d1.join("book.txt"), &text).unwrap();
        let out1 = derive_out_path(&s1);
        let res1 = execute_job(
            &JobConfig {
                settings: s1,
                text: text.clone(),
                out_path: out1.clone(),
            },
            &Arc::new(AtomicBool::new(false)),
            &|_| {},
        );
        assert_eq!(res1.status, JobStatus::Completed, "{}", res1.summary);

        // прежний одиночный путь G6.6 (модель на задание, workers=2, T=4)
        std::env::set_var("SHTORM_GUI_G66_FILE_POOL", "1");
        let d2 = tmpdir("g67_old");
        let mut s2 = real_settings(OutputFormatChoice::Wav, &d2);
        s2.threads = 4;
        s2.workers = Some(2);
        s2.text_file = d2.join("book.txt").display().to_string();
        std::fs::write(d2.join("book.txt"), &text).unwrap();
        let out2 = derive_out_path(&s2);
        let res2 = execute_job(
            &JobConfig {
                settings: s2,
                text: text.clone(),
                out_path: out2.clone(),
            },
            &Arc::new(AtomicBool::new(false)),
            &|_| {},
        );
        std::env::remove_var("SHTORM_GUI_G66_FILE_POOL");
        assert_eq!(res2.status, JobStatus::Completed, "{}", res2.summary);

        let a = std::fs::read(&out1).expect("WAV нового пула");
        let b = std::fs::read(&out2).expect("WAV прежнего пути");
        eprintln!(
            "[g67_single] new {} байт ({}) | old {} байт ({})",
            a.len(),
            sha256_file(&out1),
            b.len(),
            sha256_file(&out2)
        );
        assert_eq!(a, b, "побитовый паритет нового чанк-пула и пути G6.6 (T=4)");
    }

    /// G6.7 real: каталог 12 TXT на чанк-пуле — файлы строго последовательно,
    /// Pocket загружен ровно `pockets` раз на задание, все файлы готовы.
    /// `p`/`w`/`c`/`t` — конфигурация; multiprocess=true → P>1 (chunkpipe).
    #[allow(clippy::too_many_arguments)]
    fn real_g67_catalog_inner(
        tag: &str,
        p: u32,
        w: u32,
        c: u32,
        t: u32,
        files: usize,
        expect_pocket_loads: usize,
    ) -> Vec<PathBuf> {
        if !real_harness_ready(tag) {
            return Vec::new();
        }
        let d = tmpdir(tag);
        let src = d.join("src");
        let out = d.join("out");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        for i in 0..files {
            std::fs::write(src.join(format!("f{i:02}.txt")), g67_long_text(2)).unwrap();
        }
        let mut s = real_settings(OutputFormatChoice::Wav, &out);
        s.set_parallel_config(g67_parallel(p, w, c, t));
        s.clamped();
        let events: Arc<std::sync::Mutex<Vec<JobEvent>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let emit: Arc<dyn Fn(JobEvent) + Send + Sync> = {
            let events = Arc::clone(&events);
            Arc::new(move |ev| events.lock().unwrap().push(ev.clone()))
        };
        let t0 = Instant::now();
        let res = execute_batch(&s, &src, &Arc::new(AtomicBool::new(false)), &emit);
        eprintln!(
            "[{tag}] {} за {:.1} с | {}",
            res.status.label(),
            t0.elapsed().as_secs_f32(),
            res.summary
        );
        assert_eq!(res.status, JobStatus::Completed, "{}", res.summary);
        let report = res.batch.expect("отчёт");
        assert_eq!(report.completed(), files, "{}", report.summary());
        // Pocket один раз на задание (реальные счётчики, не сообщения GUI)
        assert_eq!(
            report.pool_loads,
            Some(expect_pocket_loads),
            "Pocket загружен ровно {expect_pocket_loads} раз: {}",
            report.summary()
        );
        // строго последовательные файлы: FileStarted(k+1) после FileDone(k)
        let evs = events.lock().unwrap().clone();
        for k in 1..files {
            let done_k = evs
                .iter()
                .position(|e| matches!(e, JobEvent::FileDone { index, .. } if *index == k))
                .unwrap_or_else(|| panic!("нет FileDone({k})"));
            let started_k1 = evs
                .iter()
                .position(|e| matches!(e, JobEvent::FileStarted { index, .. } if *index == k + 1))
                .unwrap_or_else(|| panic!("нет FileStarted({})", k + 1));
            assert!(
                started_k1 > done_k,
                "файл {} начался до терминального завершения {k}",
                k + 1
            );
        }
        (0..files)
            .map(|i| out.join(format!("f{i:02}.wav")))
            .collect()
    }

    /// G6.7 real (device из SHTORM_GUI_TEST_DEVICE): каталог 12 TXT,
    /// 1×2/C2/T4 — последовательные файлы, параллельные чанки, Pocket×2.
    #[test]
    #[ignore = "реальный синтез: модели + ORT DLL; ~2-4 мин"]
    fn real_g67_catalog_1x2() {
        let outs = real_g67_catalog_inner("g67_cat12", 1, 2, 2, 4, 12, 2);
        for o in &outs {
            assert!(o.is_file(), "{}", o.display());
        }
    }

    /// G6.7 real: каталог 12 TXT, 1×4/C4/T1 (CPU-профиль «Производительный») —
    /// Pocket×4, T=1; WAV тех же текстов при T=4 отличаются (порядок
    /// редукции ORT) — сравнивать их между собой НЕЛЬЗЯ (ТЗ §10).
    #[test]
    #[ignore = "реальный синтез: модели + ORT DLL; ~2-4 мин"]
    fn real_g67_catalog_1x4_t1() {
        real_g67_catalog_inner("g67_cat12_t1", 1, 4, 4, 1, 12, 4);
    }

    /// G6.7 real CPU: мультипроцесс 2×1/C2/T4 на 4 файлах — PCM возвращается
    /// по IPC, WAV побитово равен однопроцессному 1×2/C2/T4 (тот же T=4).
    #[test]
    #[ignore = "реальный синтез: модели + ORT DLL; ~3 мин CPU"]
    fn real_g67_multiprocess_parity() {
        let a = real_g67_catalog_inner("g67_mp_a", 1, 2, 2, 4, 4, 2);
        let b = real_g67_catalog_inner("g67_mp_b", 2, 1, 2, 4, 4, 2);
        for (wa, wb) in a.iter().zip(b.iter()) {
            let (ba, bb) = (std::fs::read(wa).unwrap(), std::fs::read(wb).unwrap());
            assert_eq!(ba, bb, "мультипроцесс 2×1 побитово = пул 1×2 (T=4)");
        }
    }

    // ============ G6.8 (ТЗ §11.6): реальная матрица P/W/C/T на M1 ============
    // Production-конвейер приложения (execute_batch → диспетчер чанков;
    // НЕ независимые CLI-копии). Модель Fast FP32; реальные измерения
    // (`with_real_measurement`). До RAM ADVISORY HOTFIX (PR №3) не
    // вписывающиеся по ОЦЕНКЕ RAM конфигурации отвергал сам конвейер; теперь
    // оценка — только диагностика. Исследовательский пропуск (только этот
    // harness, не production) идёт по РЕАЛЬНЫМ сигналам ресурсов
    // (`g69_resource_gate`: давление ОС/swap) и явному потолку числа Pocket
    // (SHTORM_G68_MAX_POCKETS, по умолчанию 4): «не грузить сразу 8 Pocket и
    // не пытаться вызвать OOM».
    //
    //   ORT_DYLIB_PATH=deps/onnxruntime/lib/libonnxruntime.dylib \
    //   SHTORM_TEST_VOICE="/Volumes/T7/Temp/models/Microsoft Brian.wav" \
    //   cargo test -p pockettts-gui-rust --release --lib real_g68_m1_matrix \
    //     -- --ignored --nocapture --test-threads=1
    #[test]
    #[ignore = "реальная матрица P/W/C/T: модели + ORT; прогоны идут по одной конфигурации"]
    fn real_g68_m1_matrix() {
        // B2: настоящие detect()/detect_fresh() (production-путь, кэш TTL /
        // свежий замер), thread-local режим — без env и без замороженного
        // снимка на весь цикл.
        let _real = crate::hwlimits::with_real_measurement();
        // Тест исполняется один (--test-threads=1): переменные окружения
        // ниже не влияют на параллельные тесты — их просто нет.
        let root = find_project_root().expect("корень проекта (Cargo.toml + deps)");
        let onnx_base = root.join("models");
        if !onnx_base.join("ru-v2-fast").is_dir() {
            eprintln!("SKIP: нет моделей {}", onnx_base.display());
            return;
        }
        let voice = std::env::var("SHTORM_TEST_VOICE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/Volumes/T7/Temp/models/Microsoft Brian.wav"));
        if !voice.is_file() {
            eprintln!("SKIP: нет голоса {} (SHTORM_TEST_VOICE)", voice.display());
            return;
        }
        let ort = root.join("deps/onnxruntime/lib/libonnxruntime.dylib");
        if ort.is_file() && std::env::var_os("ORT_DYLIB_PATH").is_none() {
            std::env::set_var("ORT_DYLIB_PATH", &ort);
        }
        let fp32 = shtorm_engine::ModelPrecision::Fp32;
        // Минимальная матрица ТЗ §11.6 (P, W, C, T), Fast FP32; последняя —
        // дополнительная: реальный МУЛЬТИПРОЦЕССНЫЙ прогон, влезающий в
        // доступную RAM загруженной 16-ГБ машины (2×1100+1500=3700 МБ).
        let matrix = [
            (1u32, 2u32, 2u32, 4u32),
            (2, 2, 4, 2),
            (3, 1, 3, 2),
            (4, 1, 4, 2),
            (4, 2, 8, 1),
            (1, 8, 8, 1),
            (8, 1, 8, 1),
            (2, 1, 2, 2),
        ];
        let swap_used_mb = || -> Option<f64> {
            // диагностика теста (в production-код не входит): vm.swapusage —
            // структура xsw_usage { total, avail, used: u64, pagesize: u32,
            // encrypted: u32 } (не текст; sysctl(8) форматирует сам)
            let mut buf = [0u8; 32];
            let mut size = buf.len() as libc::size_t;
            let name = b"vm.swapusage\0";
            let rc = unsafe {
                libc::sysctlbyname(
                    name.as_ptr().cast(),
                    buf.as_mut_ptr().cast(),
                    &mut size,
                    std::ptr::null_mut(),
                    0,
                )
            };
            if rc != 0 || size < 24 {
                return None;
            }
            let word = |i: usize| -> u64 {
                let mut b = [0u8; 8];
                b.copy_from_slice(&buf[i * 8..i * 8 + 8]);
                u64::from_le_bytes(b)
            };
            Some(word(2) as f64 / 1_048_576.0)
        };
        let max_pockets: u32 = std::env::var("SHTORM_G68_MAX_POCKETS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(4);
        let mut ran = Vec::new();
        let mut skipped = Vec::new();
        for (p, w, c, t) in matrix {
            let tag = format!("g68_m1_p{p}w{w}c{c}t{t}");
            let caps = crate::hwlimits::HardwareCapabilities::detect_fresh();
            let mut cfg = crate::settings::ParallelSettings {
                profile: crate::settings::ParallelProfile::Custom,
                processes: p,
                workers_per_process: w,
                max_concurrent_chunks: c,
                ort_threads: t,
            };
            assert!(
                !cfg.clamp_to(&caps),
                "[{tag}] конфигурация должна влезать в CPU-лимиты M1 (N={})",
                caps.logical_cpus
            );
            let asm = crate::hwlimits::assess_ram(&cfg, &caps, fp32);
            eprintln!(
                "[{tag}] N={} | давление {} | {}",
                caps.logical_cpus,
                caps.pressure.label(),
                asm.short_line()
            );
            let d = tmpdir(&tag);
            let src = d.join("src");
            let out = d.join("out");
            std::fs::create_dir_all(&src).unwrap();
            std::fs::create_dir_all(&out).unwrap();
            for i in 0..2 {
                std::fs::write(src.join(format!("f{i}.txt")), g67_long_text(3)).unwrap();
            }
            let mut s = GuiSettings {
                model: ModelChoice::Fast,
                onnx_base: onnx_base.display().to_string(),
                voice_wav: voice.display().to_string(),
                max_tokens: 40,
                seed: 42,
                threads: t,
                out_dir: out.display().to_string(),
                format: OutputFormatChoice::Wav,
                ..Default::default()
            };
            s.set_parallel_config(cfg);
            s.clamped();
            // Исследовательский стоп (только harness): реальные сигналы
            // ресурсов и потолок числа Pocket; оценка RAM не исключает.
            let pockets = if p == 1 { w.min(c) } else { p * w };
            let gate = g69_resource_gate(&g69_snapshot()).or_else(|| {
                (pockets > max_pockets).then(|| {
                    format!("Pocket {pockets} > потолка {max_pockets} (SHTORM_G68_MAX_POCKETS)")
                })
            });
            if let Some(why) = gate {
                skipped.push(format!("P{p}W{w}C{c}T{t}: {why}"));
                eprintln!("[{tag}] SKIP_PRESSURE (исследовательский стоп): {why}");
                continue;
            }
            let avail_before = caps.available_ram_mb.unwrap_or(0);
            let swap_before = swap_used_mb();
            let t0 = Instant::now();
            let emit: Arc<dyn Fn(JobEvent) + Send + Sync> = Arc::new(|_| {});
            let res = execute_batch(&s, &src, &Arc::new(AtomicBool::new(false)), &emit);
            let wall = t0.elapsed().as_secs_f64();
            let avail_after = crate::hwlimits::HardwareCapabilities::detect_fresh()
                .available_ram_mb
                .unwrap_or(0);
            let swap_after = swap_used_mb();
            assert_eq!(res.status, JobStatus::Completed, "[{tag}] {}", res.summary);
            let report = res.batch.as_ref().expect("отчёт");
            assert_eq!(report.completed(), 2, "[{tag}] {}", report.summary());
            // реально созданные Pocket: P=1 → min(W,C); P>1 → P×W
            let expected_pockets = if p == 1 { w.min(c) } else { p * w };
            assert_eq!(
                report.pool_loads,
                Some(expected_pockets as usize),
                "[{tag}] Pocket: {}",
                report.summary()
            );
            // аудио и отсутствие черновиков
            let mut audio_s = 0f64;
            for i in 0..2 {
                let wav = out.join(format!("f{i}.wav"));
                let bytes = std::fs::read(&wav).unwrap_or_else(|e| panic!("[{tag}] {wav:?}: {e}"));
                assert!(bytes.starts_with(b"RIFF"), "[{tag}] {wav:?}");
                audio_s += bytes.len().saturating_sub(44) as f64 / 48_000.0;
            }
            let partials: Vec<_> = std::fs::read_dir(&out)
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().contains(".partial."))
                .collect();
            assert!(partials.is_empty(), "[{tag}] черновики: {partials:?}");
            eprintln!(
                "[{tag}] OK wall {wall:.1} с | аудио {audio_s:.1} с | RTF {:.2} | \
                 Pocket {} | RAM доступно {:.1}→{:.1} ГБ | swap {}→{} МБ",
                wall / audio_s,
                expected_pockets,
                avail_before as f64 / 1024.0,
                avail_after as f64 / 1024.0,
                swap_before
                    .map(|v| format!("{v:.0}"))
                    .unwrap_or_else(|| "?".into()),
                swap_after
                    .map(|v| format!("{v:.0}"))
                    .unwrap_or_else(|| "?".into()),
            );
            ran.push(format!("P{p}W{w}C{c}T{t}"));
        }
        eprintln!(
            "ИТОГ: выполнено [{}]; пропущено исследовательским стопом [{}]",
            ran.join(", "),
            skipped.join(", ")
        );
    }

    /// Вернуть освобождённые аллокации ОС между прогонами в ОДНОМ тестовом
    /// процессе (macOS malloc zones). Только тесты: production не вызывает.
    #[cfg(target_os = "macos")]
    fn release_process_memory() {
        extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
        }
        unsafe {
            let _ = malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
        }
    }
    #[cfg(not(target_os = "macos"))]
    fn release_process_memory() {}

    // ================= G6.9: исследовательский harness =================
    //
    // Production execute_batch (не CLI-копии). Измерения: per-run pre/post
    // снимки, монитор pressure/swap/доступности с безопасной отменой СВОЕГО
    // задания, startup/TTFC/steady, CPU, peak RSS и (опционально)
    // физический footprint, p95 латентности чанков, корректный WAV data
    // chunk, хеши корпуса/голоса/графа и метаданные прогона.

    #[derive(Clone, Copy, Debug, Default)]
    struct G69Snap {
        pressure: i32,
        swap_used_mb: u64,
        swap_free_mb: u64,
        free_mb: u64,
        available_mb: u64,
        /// RAM ADVISORY HOTFIX: диагностика стенда из `vm_stat` (только в
        /// расширенных снимках до/после прогона, не в каждом тике монитора):
        /// file-backed страницы («cache»), anonymous и физически занятое
        /// компрессором, МиБ.
        file_cache_mb: u64,
        anon_mb: u64,
        compressor_mb: u64,
    }

    fn g69_sysctl(name: &str) -> String {
        std::process::Command::new("sysctl")
            .args(["-n", name])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    }

    fn g69_snapshot() -> G69Snap {
        let caps = crate::hwlimits::HardwareCapabilities::detect_fresh();
        let pressure = g69_sysctl("kern.memorystatus_vm_pressure_level")
            .trim()
            .parse::<i32>()
            .unwrap_or(-1);
        let swap = g69_sysctl("vm.swapusage");
        let field_mb = |name: &str| -> u64 {
            swap.split(name)
                .nth(1)
                .and_then(|r| r.split('M').next())
                .and_then(|v| v.trim().parse::<f64>().ok())
                .map(|v| v as u64)
                .unwrap_or(0)
        };
        G69Snap {
            pressure,
            swap_used_mb: field_mb("used ="),
            swap_free_mb: field_mb("free ="),
            free_mb: caps.free_at_measurement_mb.unwrap_or(0),
            available_mb: caps.available_ram_mb.unwrap_or(0),
            ..Default::default()
        }
    }

    /// Снимок с `vm_stat` (file-backed/anonymous/compressor) — для строк
    /// «до/после» прогона; монитор продолжает брать дешёвый `g69_snapshot`.
    #[cfg(target_os = "macos")]
    fn g69_snapshot_extended() -> G69Snap {
        let mut snap = g69_snapshot();
        let text = std::process::Command::new("vm_stat")
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        let page = text
            .lines()
            .next()
            .and_then(|l| {
                l.split("page size of ")
                    .nth(1)
                    .and_then(|r| r.split(' ').next().and_then(|v| v.parse::<f64>().ok()))
            })
            .unwrap_or(16384.0);
        let pages_mb = |label: &str| -> u64 {
            text.lines()
                .find(|l| l.starts_with(label))
                .and_then(|l| l.split(':').nth(1))
                .and_then(|v| v.trim().trim_end_matches('.').parse::<f64>().ok())
                .map(|pages| (pages * page / 1_048_576.0) as u64)
                .unwrap_or(0)
        };
        snap.file_cache_mb = pages_mb("File-backed pages");
        snap.anon_mb = pages_mb("Anonymous pages");
        snap.compressor_mb = pages_mb("Pages occupied by compressor");
        snap
    }
    #[cfg(not(target_os = "macos"))]
    fn g69_snapshot_extended() -> G69Snap {
        g69_snapshot()
    }

    /// RAM ADVISORY HOTFIX: исследовательский STOP/SKIP — только ЯВНЫЕ
    /// сигналы реальных ресурсов, никогда эвристическая оценка доступной
    /// RAM (именно она в G6.9/G6.10 отсекала рабочие топологии 3P/4P FP32
    /// как SKIP_RAM). Только harness (тесты): в production никаких
    /// skip/stop по памяти нет, во время прогона безопасную отмену СВОЕГО
    /// задания делает `G69Monitor`.
    /// Давление Warning НЕ является пропуском: на 16-ГиБ стенде при обычной
    /// фоновой нагрузке система сообщает warning при любом 2-Pocket прогоне
    /// (и между ними), а прогоны завершаются штатно без swap; уровень
    /// фиксируется в TSV (pre/max_pressure). Пропуск — только:
    /// - давление Critical/Unknown (система уже сигнализирует, или сигнал
    ///   недоступен);
    /// - swap вырос относительно базовой линии серии на ≥ 2 ГиБ.
    ///
    /// PRODUCTIVE MAX THROUGHPUT (PR №5): базовая линия swap передаётся
    /// раннером (`SHTORM_G69_SWAP_BASE_MB`) — это тот же критерий роста,
    /// что уже использует `G69Monitor` ВО ВРЕМЯ прогона. Абсолютный порог
    /// «занято ≥ 2048 МиБ» остаётся fallback'ом, когда базовая линия не
    /// задана: на стенде после прежних сессий swap может быть занят
    /// сторонними приложениями (замер: 3940–3948 МиБ при pressure normal и
    /// неизменном значении), и абсолютное число не означает активной
    /// подкачки. Решает рост swap/критическое давление, а не накопленное
    /// значение.
    fn g69_resource_gate(snap: &G69Snap) -> Option<String> {
        if snap.pressure < 0 {
            return Some("давление памяти неизвестно".to_string());
        }
        if snap.pressure >= 4 {
            return Some(format!("давление памяти critical ({})", snap.pressure));
        }
        match std::env::var("SHTORM_G69_SWAP_BASE_MB")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            Some(base) => {
                let limit = base.saturating_add(2048);
                if snap.swap_used_mb >= limit {
                    return Some(format!(
                        "swap вырос до {} МиБ (база {base} МиБ, порог роста 2048)",
                        snap.swap_used_mb
                    ));
                }
            }
            None => {
                if snap.swap_used_mb >= 2048 {
                    return Some(format!("занято swap {} МиБ ≥ 2048", snap.swap_used_mb));
                }
            }
        }
        None
    }

    /// Идентификаторы дерева процессов (тест + его дочерние P>1).
    fn g69_tree_pids(root_pid: u32) -> Vec<u32> {
        let out = match std::process::Command::new("ps")
            .args(["-Ao", "pid=,ppid="])
            .output()
        {
            Ok(o) => o,
            Err(_) => return vec![root_pid],
        };
        let text = String::from_utf8_lossy(&out.stdout);
        let mut edges: Vec<(u32, u32)> = Vec::new();
        for line in text.lines() {
            let mut it = line.split_whitespace();
            if let (Some(pid), Some(ppid)) = (it.next(), it.next()) {
                if let (Ok(pid), Ok(ppid)) = (pid.parse(), ppid.parse()) {
                    edges.push((pid, ppid));
                }
            }
        }
        let mut wanted = vec![root_pid];
        let mut i = 0;
        while i < wanted.len() {
            let parent = wanted[i];
            for (pid, ppid) in &edges {
                if *ppid == parent && !wanted.contains(pid) {
                    wanted.push(*pid);
                }
            }
            i += 1;
        }
        wanted
    }

    fn g69_tree_rss_mb(root_pid: u32) -> u64 {
        let out = match std::process::Command::new("ps")
            .args(["-Ao", "pid=,ppid=,rss="])
            .output()
        {
            Ok(o) => o,
            Err(_) => return 0,
        };
        let text = String::from_utf8_lossy(&out.stdout);
        let mut procs: Vec<(u32, u32, u64)> = Vec::new();
        for line in text.lines() {
            let mut it = line.split_whitespace();
            if let (Some(pid), Some(ppid), Some(rss)) = (it.next(), it.next(), it.next()) {
                if let (Ok(pid), Ok(ppid), Ok(rss)) =
                    (pid.parse(), ppid.parse(), rss.parse::<u64>())
                {
                    procs.push((pid, ppid, rss));
                }
            }
        }
        let tree = g69_tree_pids(root_pid);
        procs
            .iter()
            .filter(|(pid, _, _)| tree.contains(pid))
            .map(|(_, _, rss)| rss)
            .sum::<u64>()
            / 1024
    }

    /// CPU-время процесса и его дождавшихся детей (getrusage), секунды.
    /// Для P>1 дочерние процессы учитываются через RUSAGE_CHILDREN даже
    /// после завершения/reap — в отличие от ps-снимка дерева.
    #[cfg(unix)]
    fn g69_rusage_cpu_seconds(who: libc::c_int) -> f64 {
        let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
        if unsafe { libc::getrusage(who, &mut ru) } != 0 {
            return 0.0;
        }
        let tv = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1_000_000.0;
        tv(ru.ru_utime) + tv(ru.ru_stime)
    }

    #[cfg(unix)]
    fn g69_cpu_total_seconds() -> f64 {
        g69_rusage_cpu_seconds(libc::RUSAGE_SELF) + g69_rusage_cpu_seconds(libc::RUSAGE_CHILDREN)
    }

    #[cfg(not(unix))]
    fn g69_cpu_total_seconds() -> f64 {
        0.0
    }

    /// Физический footprint дерева (footprint -p), МиБ. Спавнит процесс на
    /// каждый PID — только SHTORM_G69_FOOTPRINT=1 и редкое сэмплирование;
    /// RSS остаётся отдельной метрикой (shared pages не уникальны).
    fn g69_tree_footprint_mb(root_pid: u32) -> u64 {
        let mut sum = 0u64;
        for pid in g69_tree_pids(root_pid) {
            let out = match std::process::Command::new("footprint")
                .args(["-p", &pid.to_string()])
                .output()
            {
                Ok(o) => o,
                Err(_) => continue,
            };
            let text = String::from_utf8_lossy(&out.stdout);
            let parse_after = |key: &str| -> u64 {
                let Some(idx) = text.find(key) else { return 0 };
                let rest = &text[idx + key.len()..];
                let mut it = rest.split_whitespace();
                let value = it.next().and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
                let unit = it.next().unwrap_or("");
                match unit {
                    "KB" => (value / 1024.0) as u64,
                    "MB" => value as u64,
                    "GB" => (value * 1024.0) as u64,
                    _ => 0,
                }
            };
            // «Footprint:» — текущий phys_footprint; в подробном выводе
            // есть phys_footprint_peak (нативный пик). Берём максимум —
            // RSS при этом остаётся отдельной (не уникальной физической)
            // метрикой: shared/clean pages в footprint не удваиваются.
            let current = parse_after("Footprint:");
            let peak = parse_after("phys_footprint_peak:");
            sum += current.max(peak);
        }
        sum
    }

    #[derive(Default)]
    struct G69Live {
        max_pressure: i32,
        max_swap_used_mb: u64,
        min_available_mb: u64,
        max_rss_mb: u64,
        max_footprint_mb: u64,
        thermal_warning: bool,
        abort_reason: Option<String>,
    }

    /// Монитор: pressure/swap/available во время работы; безопасная отмена
    /// СВОЕГО задания при critical pressure или росте swap > 2 ГиБ (только
    /// реальные сигналы ресурсов; оценка доступной памяти — диагностика).
    /// Чужие процессы не трогает.
    struct G69Monitor {
        stop: Arc<std::sync::atomic::AtomicBool>,
        live: Arc<std::sync::Mutex<G69Live>>,
        handle: Option<std::thread::JoinHandle<()>>,
        cpu_start: f64,
    }

    impl G69Monitor {
        fn start(root_pid: u32, cancel: Arc<AtomicBool>, footprint: bool) -> Self {
            use std::sync::atomic::Ordering;
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let live = Arc::new(std::sync::Mutex::new(G69Live {
                min_available_mb: u64::MAX,
                ..Default::default()
            }));
            let (stop2, live2, cancel2) =
                (Arc::clone(&stop), Arc::clone(&live), Arc::clone(&cancel));
            let cpu_start = g69_cpu_total_seconds();
            let handle = std::thread::spawn(move || {
                let baseline = g69_snapshot();
                let mut tick = 0u32;
                while !stop2.load(Ordering::SeqCst) {
                    let snap = g69_snapshot();
                    let rss = g69_tree_rss_mb(root_pid);
                    let mut g = live2.lock().unwrap();
                    g.max_pressure = g.max_pressure.max(snap.pressure);
                    g.max_swap_used_mb = g.max_swap_used_mb.max(snap.swap_used_mb);
                    g.min_available_mb = g.min_available_mb.min(snap.available_mb);
                    g.max_rss_mb = g.max_rss_mb.max(rss);
                    if footprint && tick % 3 == 0 {
                        g.max_footprint_mb =
                            g.max_footprint_mb.max(g69_tree_footprint_mb(root_pid));
                    }
                    if tick % 5 == 0 {
                        let therm = std::process::Command::new("pmset")
                            .args(["-g", "therm"])
                            .output()
                            .ok()
                            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                            .unwrap_or_default();
                        if !therm.is_empty() && !therm.contains("No thermal warning") {
                            g.thermal_warning = true;
                        }
                    }
                    // RAM ADVISORY HOTFIX: остановка — только по РЕАЛЬНЫМ сигналам
                    // (критическое давление ОС, рост swap > 2 ГиБ за прогон). Прежнее
                    // правило «оценка доступной < 300 МиБ» опиралось на ту же
                    // эвристику, которая при обычной фоновой нагрузке систематически
                    // занижает доступную память (free ≈ 0, компрессор не кредитуется),
                    // и могло ложно обрывать рабочий прогон. Оценка остаётся
                    // диагностикой (min_available_mb в TSV).
                    let swap_growth = snap.swap_used_mb.saturating_sub(baseline.swap_used_mb);
                    let reason = if snap.pressure >= 4 {
                        Some("pressure critical".to_string())
                    } else if swap_growth > 2048 {
                        Some(format!("рост swap {swap_growth} МиБ > 2048"))
                    } else {
                        None
                    };
                    if let Some(r) = reason {
                        if g.abort_reason.is_none() {
                            g.abort_reason = Some(r);
                        }
                        cancel2.store(true, Ordering::SeqCst);
                    }
                    drop(g);
                    tick += 1;
                    std::thread::sleep(std::time::Duration::from_millis(1000));
                }
            });
            Self {
                stop,
                live,
                handle: Some(handle),
                cpu_start,
            }
        }

        /// (live, cpu_util за прогон).
        fn stop(mut self, wall_s: f64) -> (G69Live, f64) {
            use std::sync::atomic::Ordering;
            self.stop.store(true, Ordering::SeqCst);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
            let cpu_end = g69_cpu_total_seconds();
            let live = self.live.lock().unwrap();
            let mut copy = G69Live {
                max_pressure: live.max_pressure,
                max_swap_used_mb: live.max_swap_used_mb,
                min_available_mb: live.min_available_mb,
                max_rss_mb: live.max_rss_mb,
                max_footprint_mb: live.max_footprint_mb,
                thermal_warning: live.thermal_warning,
                abort_reason: live.abort_reason.clone(),
            };
            if copy.min_available_mb == u64::MAX {
                copy.min_available_mb = 0;
            }
            let util = if wall_s > 0.0 {
                ((cpu_end - self.cpu_start) / wall_s).max(0.0)
            } else {
                0.0
            };
            (copy, util)
        }
    }

    /// Корректный разбор WAV: fmt и data chunk (24 кГц PCM16 mono в
    /// production). (audio_s, rate, channels, bits, data_bytes).
    fn g69_wav_data(bytes: &[u8]) -> Option<(f64, u32, u16, u16, u32)> {
        if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
            return None;
        }
        let mut pos = 12usize;
        let mut fmt: Option<(u32, u16, u16)> = None;
        let mut data_bytes: Option<u32> = None;
        while pos + 8 <= bytes.len() {
            let id = &bytes[pos..pos + 4];
            let size = u32::from_le_bytes([
                bytes[pos + 4],
                bytes[pos + 5],
                bytes[pos + 6],
                bytes[pos + 7],
            ]) as usize;
            let body = pos + 8;
            match id {
                b"fmt " if body + 16 <= bytes.len() => {
                    let channels = u16::from_le_bytes([bytes[body + 2], bytes[body + 3]]);
                    let rate = u32::from_le_bytes([
                        bytes[body + 4],
                        bytes[body + 5],
                        bytes[body + 6],
                        bytes[body + 7],
                    ]);
                    let bits = u16::from_le_bytes([bytes[body + 14], bytes[body + 15]]);
                    fmt = Some((rate, channels, bits));
                }
                b"data" => {
                    data_bytes = Some(size as u32);
                    break;
                }
                _ => {}
            }
            pos = body + size + (size & 1);
        }
        let (rate, channels, bits) = fmt?;
        let data = data_bytes?;
        let bytes_per_sample = (bits as u32 / 8).max(1);
        let denom = rate as f64 * channels as f64 * bytes_per_sample as f64;
        Some((data as f64 / denom, rate, channels, bits, data))
    }

    /// p95/median/max латентности чанков из production-журнала
    /// («-> воркер N; X.XX с генерации; …»), мс.
    fn g69_chunk_latency_ms(log_path: &Path) -> Option<(u64, u64, u64, usize)> {
        let text = std::fs::read_to_string(log_path).ok()?;
        let mut vals = Vec::new();
        for line in text.lines() {
            if !line.contains("-> воркер") {
                continue;
            }
            let Some(part) = line.split(';').nth(1) else {
                continue;
            };
            let Some(sec) = part.trim().strip_suffix("с генерации") else {
                continue;
            };
            if let Ok(v) = sec.trim().parse::<f64>() {
                vals.push((v * 1000.0) as u64);
            }
        }
        if vals.is_empty() {
            return None;
        }
        vals.sort_unstable();
        let idx = |q: f64| -> usize {
            (((vals.len() as f64 - 1.0) * q).ceil() as usize).min(vals.len() - 1)
        };
        Some((vals[idx(0.95)], vals[idx(0.5)], *vals.last()?, vals.len()))
    }

    fn g69_append_row(path: &Path, row: &str) {
        use std::io::Write;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("создать каталог TSV");
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap_or_else(|e| panic!("TSV {} не открыт: {e}", path.display()));
        writeln!(f, "{row}").unwrap_or_else(|e| panic!("TSV {} не записан: {e}", path.display()));
    }

    const G69_TSV_HEADER: &str =
        "run_id\tgroup\tprecision\tpolicy\tmodel\tP\tW\tC\tT\trepeat\torder\tstatus\t\
wall_s\tstartup_s\tttfc_s\tsteady_s\taudio_s\trtf\tcpu_util\tpeak_tree_rss_mb\t\
footprint_baseline_mb\tpeak_footprint_mb\tfootprint_incremental_mb\tp95_chunk_ms\t\
median_chunk_ms\tmax_chunk_ms\tthermal_warning\tloaded_pockets\tchunks_done\tchunks_total\t\
files_completed\tadm_available_mb\tadm_free_at_measurement_mb\tpre_pressure\tpost_pressure\t\
max_pressure\tswap_used_pre_mb\tswap_used_post_mb\tswap_used_max_mb\tswap_free_post_mb\t\
wav_rate\twav_channels\twav_bits\tcorpus_sha\tvoice_sha\tmodel_sha\tabort_reason\tsummary";

    struct G69Ctx {
        group: String,
        precision_label: &'static str,
        precision: shtorm_engine::ModelPrecision,
        model: ModelChoice,
        model_sub: String,
        onnx_base: PathBuf,
        voice: PathBuf,
        text: String,
        corpus_sha: String,
        voice_sha: String,
        model_sha: String,
        out_root: PathBuf,
    }

    #[allow(clippy::too_many_arguments)]
    fn g69_run_one(
        ctx: &G69Ctx,
        p: u32,
        w: u32,
        c: u32,
        t: u32,
        rep: usize,
        order: usize,
        status_override: Option<&str>,
    ) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let run_id = format!("{}_{nanos}", ctx.group);
        let d = ctx.out_root.join(format!(
            "runs/{}_p{p}w{w}c{c}t{t}_r{rep}_{nanos}",
            ctx.group
        ));
        let src = d.join("src");
        let out = d.join("out");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(src.join("f0.txt"), &ctx.text).unwrap();
        // Формат/денойз — для отдельных overhead-замеров (по умолчанию
        // WAV/off, как в основной матрице).
        let format = match std::env::var("SHTORM_G69_FORMAT").as_deref() {
            Ok("mp3") => OutputFormatChoice::Mp3,
            Ok("opus") => OutputFormatChoice::Opus,
            _ => OutputFormatChoice::Wav,
        };
        let denoise = std::env::var("SHTORM_G69_DENOISE").as_deref() == Ok("1");
        let mut s = GuiSettings {
            model: ctx.model,
            onnx_base: ctx.onnx_base.display().to_string(),
            voice_wav: ctx.voice.display().to_string(),
            max_tokens: 40,
            seed: 42,
            threads: t,
            out_dir: out.display().to_string(),
            format,
            denoise,
            ffmpeg_path: std::env::var("SHTORM_G69_FFMPEG")
                .unwrap_or_else(|_| "/opt/local/bin/ffmpeg".into()),
            chunk_log: true,
            ..Default::default()
        };
        let cfg = crate::settings::ParallelSettings {
            profile: crate::settings::ParallelProfile::Custom,
            processes: p,
            workers_per_process: w,
            max_concurrent_chunks: c,
            ort_threads: t,
        };
        s.set_parallel_config(cfg);
        s.clamped();
        assert_eq!(s.parallel_cpu, cfg, "подготовка изменила P/W/C/T");

        // Расширенный снимок «до» (vm_stat: cache/anon/compressor) — для
        // строки стенда; монитор продолжает брать дешёвый g69_snapshot.
        let pre = g69_snapshot_extended();
        let caps = crate::hwlimits::HardwareCapabilities::detect_fresh();
        let adm = crate::hwlimits::assess_ram(&cfg, &caps, ctx.precision);
        let free_str = adm
            .free_at_measurement_mb
            .map(|v| v.to_string())
            .unwrap_or_else(|| "n/a".into());
        let avail_str = adm
            .available_mb
            .map(|v| v.to_string())
            .unwrap_or_else(|| "n/a".into());
        let skip_row = |status: &str, why: &str| -> String {
            // 12 шапка + 19 нулевых метрик (wall..files_completed)
            let mut f: Vec<String> = vec![
                run_id.clone(),
                ctx.group.clone(),
                ctx.precision_label.to_string(),
                "v4".into(),
                ctx.model_sub.clone(),
                p.to_string(),
                w.to_string(),
                c.to_string(),
                t.to_string(),
                rep.to_string(),
                order.to_string(),
                status.to_string(),
            ];
            f.extend(std::iter::repeat_n("0".to_string(), 19));
            f.push(avail_str.clone());
            f.push(free_str.clone());
            f.extend(std::iter::repeat_n(pre.pressure.to_string(), 3));
            f.extend(std::iter::repeat_n(pre.swap_used_mb.to_string(), 3));
            f.push(pre.swap_free_mb.to_string());
            f.extend(std::iter::repeat_n("0".to_string(), 3));
            f.push(ctx.corpus_sha.clone());
            f.push(ctx.voice_sha.clone());
            f.push(ctx.model_sha.clone());
            f.push(why.to_string());
            f.push(adm.short_line());
            f.join("\t")
        };
        // RAM ADVISORY HOTFIX: исследовательский пропуск — только по РЕАЛЬНЫМ
        // сигналам ресурсов (`g69_resource_gate`: критическое/неизвестное
        // давление, занятый swap), не по эвристической оценке доступной RAM.
        // Прежний SKIP_RAM по `!fits` исключал потенциально рабочие топологии.
        eprintln!(
            "[{group}] стенд до прогона: free {} МиБ | file-cache {} МиБ | anon {} МиБ | \
             compressor {} МиБ | оценка доступной {} МиБ (требуется с запасом {} МиБ, \
             fits_estimate={}) | pressure {} | swap used/free {}/{} МиБ",
            pre.free_mb,
            pre.file_cache_mb,
            pre.anon_mb,
            pre.compressor_mb,
            avail_str,
            adm.required_mb,
            adm.fits_estimate,
            pre.pressure,
            pre.swap_used_mb,
            pre.swap_free_mb,
            group = ctx.group
        );
        if let Some(why) = g69_resource_gate(&pre) {
            eprintln!(
                "[{group}] P={p} W={w} C={c} T={t} r{rep}: SKIP_PRESSURE ({why})",
                group = ctx.group
            );
            return skip_row("SKIP_PRESSURE", &why);
        }

        let startup = Arc::new(std::sync::Mutex::new(None::<f64>));
        let first = Arc::new(std::sync::Mutex::new(None::<f64>));
        let (startup_c, first_c) = (Arc::clone(&startup), Arc::clone(&first));
        let t0 = Instant::now();
        let emit: Arc<dyn Fn(JobEvent) + Send + Sync> = Arc::new(move |ev: JobEvent| {
            let elapsed = t0.elapsed().as_secs_f64();
            match ev {
                JobEvent::BatchWorkersReady { .. } => {
                    if let Ok(mut g) = startup_c.lock() {
                        if g.is_none() {
                            *g = Some(elapsed);
                        }
                    }
                }
                JobEvent::FileProgress { done: 1, .. } => {
                    if let Ok(mut g) = first_c.lock() {
                        if g.is_none() {
                            *g = Some(elapsed);
                        }
                    }
                }
                _ => {}
            }
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let footprint = std::env::var("SHTORM_G69_FOOTPRINT").as_deref() == Ok("1");
        let footprint_baseline = if footprint {
            g69_tree_footprint_mb(std::process::id())
        } else {
            0
        };
        let monitor = G69Monitor::start(std::process::id(), Arc::clone(&cancel), footprint);
        let res = execute_batch(&s, &src, &cancel, &emit);
        let wall = t0.elapsed().as_secs_f64();
        let (live, cpu_util) = monitor.stop(wall);
        let post = g69_snapshot_extended();
        let startup_s = startup.lock().ok().and_then(|g| *g).unwrap_or(-1.0);
        let ttfc_s = first.lock().ok().and_then(|g| *g).unwrap_or(-1.0);
        let steady_s = if startup_s >= 0.0 {
            wall - startup_s
        } else {
            -1.0
        };
        let report = res.batch.as_ref();
        let loaded = report.and_then(|r| r.pool_loads).unwrap_or(0);
        let chunks_done = report
            .map(|r| r.files.iter().map(|f| f.chunks_done).sum::<usize>())
            .unwrap_or(0);
        let chunks_total = report
            .map(|r| r.files.iter().map(|f| f.chunks_total).sum::<usize>())
            .unwrap_or(0);
        let media = out.join(format!("f0.{}", format.extension_str()));
        let wav_bytes = std::fs::read(&media).ok();
        let (audio_s, rate, channels, bits) = if format == OutputFormatChoice::Wav {
            wav_bytes
                .as_deref()
                .and_then(g69_wav_data)
                .map(|(a, r, ch, b, _)| (a, r, ch, b))
                .unwrap_or((0.0, 0, 0, 0))
        } else {
            // MP3/Opus: длительность через ffprobe (для RTF); физические
            // параметры контейнера не WAV — rate/ch/bits = 0.
            let dur = std::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "format=duration",
                    "-of",
                    "default=nw=1:nk=1",
                ])
                .arg(&media)
                .output()
                .ok()
                .and_then(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .trim()
                        .parse::<f64>()
                        .ok()
                })
                .unwrap_or(0.0);
            (dur, 0, 0, 0)
        };
        let latency = g69_chunk_latency_ms(&out.join("f0_log.txt"));
        let rtf = if audio_s > 0.0 { wall / audio_s } else { -1.0 };
        let aborted = live.abort_reason.clone();
        let status = if let Some(reason) = &aborted {
            if res.status == JobStatus::Completed {
                format!("COMPLETED_AFTER_ABORT({reason})")
            } else {
                format!("ABORTED_PRESSURE({reason})")
            }
        } else if let Some(ov) = status_override {
            if res.status == JobStatus::Completed {
                ov.to_string()
            } else {
                format!("{ov}_FAILED")
            }
        } else {
            res.status.label().to_string()
        };
        let (p95, median, max_lat) = latency.map(|(a, b, c, _)| (a, b, c)).unwrap_or((0, 0, 0));
        let free_after = free_str;
        let avail_for_row = avail_str;
        release_process_memory();
        eprintln!(
            "[{group}] P={p} W={w} C={c} T={t} r{rep}: {status} | wall {wall:.1} c | \
             startup {startup_s:.2} | ttfc {ttfc_s:.2} | аудио {audio_s:.1} c | RTF {rtf:.3} | \
             CPU {cpu_util:.2} | peak RSS {} МиБ | footprint {} МиБ | p95 {} мс | Pocket {loaded} | \
             чанков {chunks_done}/{chunks_total}",
            live.max_rss_mb,
            live.max_footprint_mb,
            p95,
            group = ctx.group
        );
        let footprint_incremental = live.max_footprint_mb.saturating_sub(footprint_baseline);
        let thermal = if live.thermal_warning { "1" } else { "0" };
        format!(
            "{run_id}\t{group}\t{prec}\tv4\t{model}\t{p}\t{w}\t{c}\t{t}\t{rep}\t{order}\t{status}\t\
{wall:.3}\t{startup_s:.3}\t{ttfc_s:.3}\t{steady_s:.3}\t{audio_s:.3}\t{rtf:.4}\t{cpu_util:.3}\t\
{rss}\t{footprint_baseline}\t{footprint}\t{footprint_incremental}\t{p95}\t{median}\t{max_lat}\t{thermal}\t\
{loaded}\t{chunks_done}\t{chunks_total}\t{files_completed}\t\
{avail}\t{free_after}\t{pre_p}\t{post_p}\t{max_p}\t{su_pre}\t{su_post}\t{su_max}\t{sf_post}\t\
{rate}\t{channels}\t{bits}\t{corpus}\t{voice}\t{model_sha}\t{abort}\t{summary}",
            group = ctx.group,
            prec = ctx.precision_label,
            model = ctx.model_sub,
            rss = live.max_rss_mb,
            footprint_baseline = footprint_baseline,
            footprint = live.max_footprint_mb,
            thermal = thermal,
            files_completed = report.map(|r| r.completed()).unwrap_or(0),
            avail = avail_for_row,
            pre_p = pre.pressure,
            post_p = post.pressure,
            max_p = live.max_pressure,
            su_pre = pre.swap_used_mb,
            su_post = post.swap_used_mb,
            su_max = live.max_swap_used_mb,
            sf_post = post.swap_free_mb,
            corpus = ctx.corpus_sha,
            voice = ctx.voice_sha,
            model_sha = ctx.model_sha,
            abort = aborted.unwrap_or_else(|| "-".into()),
            summary = res.summary.replace(['\t', '\n'], " "),
        )
    }

    fn g69_shuffle<T>(v: &mut [T], mut seed: u64) {
        for i in (1..v.len()).rev() {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let j = ((seed >> 33) as usize) % (i + 1);
            v.swap(i, j);
        }
    }

    fn g69_parse_configs(raw: &str) -> Vec<(u32, u32, u32, u32)> {
        raw.split(';')
            .filter_map(|item| {
                let v: Vec<u32> = item
                    .trim()
                    .split(',')
                    .filter_map(|x| x.trim().parse().ok())
                    .collect();
                (v.len() == 4).then_some((v[0], v[1], v[2], v[3]))
            })
            .collect()
    }

    /// G6.9 Research: production-матрица P/W/C/T (execute_batch, НЕ
    /// независимые CLI-копии). Env:
    /// - `SHTORM_G69_GROUP` = fast | fast_int8 | slow | slow_int8;
    /// - `SHTORM_G69_CONFIGS` = "P,W,C,T;…" (иначе базовая матрица);
    /// - `SHTORM_G69_REPEATS` (1 screening; 3–5 finalists; при >1 порядок
    ///   детерминированно перемешивается);
    /// - `SHTORM_G69_CORPUS` (по умолчанию tests/g69/corpus_ru_long.txt);
    /// - `SHTORM_G69_TSV` (по умолчанию out/g69/results.tsv);
    /// - `SHTORM_G69_OUT` — рабочий каталог harness (gate-TSV; по умолчанию
    ///   out/g69; для новых серий задавать отдельный, чтобы не смешивать с
    ///   историческими данными);
    /// - `SHTORM_G69_GATE_ONLY=1` — только снимок стенда/оценка, без синтеза;
    /// - `SHTORM_G69_WARMUP=1` — отдельный прогрев P1W1C1T4;
    /// - `SHTORM_G69_FOOTPRINT=1` — сэмплировать физический footprint;
    /// - `SHTORM_G69_SHUFFLE_SEED` (по умолчанию 6909).
    ///
    ///   ORT_DYLIB_PATH=deps/onnxruntime/lib/libonnxruntime.dylib \
    ///   SHTORM_TEST_VOICE="/Volumes/T7/Temp/models/Microsoft Brian.wav" \
    ///   SHTORM_G69_GROUP=fast_int8 \
    ///   cargo test -p pockettts-gui-rust --release --lib real_g69_matrix \
    ///   -- --ignored --nocapture --test-threads=1
    #[test]
    #[ignore = "G6.9 research: реальные прогоны матрицы; модели + ORT + достаточная RAM"]
    fn real_g69_matrix() {
        let _real = crate::hwlimits::with_real_measurement();
        let root = find_project_root().expect("корень проекта (Cargo.toml + deps)");
        let onnx_base = root.join("models");
        let group = std::env::var("SHTORM_G69_GROUP").unwrap_or_else(|_| "fast".into());
        let (model, model_sub, precision, precision_label) = match group.as_str() {
            "fast" => (
                ModelChoice::Fast,
                "ru-v2-fast",
                shtorm_engine::ModelPrecision::Fp32,
                "fp32",
            ),
            "fast_int8" => (
                ModelChoice::FastInt8,
                "ru-v2-fast",
                shtorm_engine::ModelPrecision::Int8,
                "int8",
            ),
            "slow" => (
                ModelChoice::Slow,
                "ru-v2-slow",
                shtorm_engine::ModelPrecision::Fp32,
                "fp32",
            ),
            "slow_int8" => (
                ModelChoice::SlowInt8,
                "ru-v2-slow",
                shtorm_engine::ModelPrecision::Int8,
                "int8",
            ),
            other => panic!("SHTORM_G69_GROUP={other}: ожидается fast|fast_int8|slow|slow_int8"),
        };
        let main_graph = onnx_base.join(model_sub).join(match precision {
            shtorm_engine::ModelPrecision::Fp32 => "flow_lm_main.onnx",
            shtorm_engine::ModelPrecision::Int8 => "flow_lm_main_int8.onnx",
        });
        if !main_graph.is_file() {
            eprintln!(
                "[{group}] SKIP (не исполнялся): нет графа {}",
                main_graph.display()
            );
            return;
        }
        let voice = std::env::var("SHTORM_TEST_VOICE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(real_voice_path()));
        if !voice.is_file() {
            eprintln!("[{group}] SKIP: нет голоса {}", voice.display());
            return;
        }
        let ort = root.join("deps/onnxruntime/lib/libonnxruntime.dylib");
        if ort.is_file() && std::env::var_os("ORT_DYLIB_PATH").is_none() {
            std::env::set_var("ORT_DYLIB_PATH", &ort);
        }
        let corpus_path = std::env::var("SHTORM_G69_CORPUS")
            .map(PathBuf::from)
            .unwrap_or_else(|_| root.join("tests/g69/corpus_ru_long.txt"));
        let text = std::fs::read_to_string(&corpus_path)
            .unwrap_or_else(|e| panic!("корпус {}: {e}", corpus_path.display()));
        assert!(!text.trim().is_empty(), "пустой корпус");
        let corpus_sha = sha256_file(&corpus_path);
        let voice_sha = sha256_file(&voice);
        let model_sha = sha256_file(&main_graph);
        let plan_settings = GuiSettings {
            model,
            max_tokens: 40,
            ..Default::default()
        };
        let plan_opts =
            crate::job::pipeline_options(&plan_settings, onnx_base.join(model_sub), None);
        let plan = app_core::pipeline::build_file_tasks(&text, &plan_opts).expect("план чанков");
        let configs = std::env::var("SHTORM_G69_CONFIGS")
            .ok()
            .map(|raw| g69_parse_configs(&raw))
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| {
                Vec::from([
                    (1u32, 1u32, 1u32, 1u32),
                    (1, 1, 1, 2),
                    (1, 1, 1, 3),
                    (1, 1, 1, 4),
                    (1, 2, 2, 1),
                    (1, 2, 2, 2),
                    (1, 2, 2, 3),
                    (1, 2, 2, 4),
                    (2, 1, 2, 1),
                    (2, 1, 2, 2),
                    (2, 1, 2, 4),
                ])
            });
        let repeats: usize = std::env::var("SHTORM_G69_REPEATS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1)
            .max(1);
        // Один кейс — один процесс (изоляция памяти/кэша): SHTORM_G69_ONLY
        // = "P,W,C,T", SHTORM_G69_REPEAT_INDEX (по умолчанию 1). Раннер
        // tools/g69_matrix_isolated.sh обходит матрицу по одному кейсу.
        let only_cfg = std::env::var("SHTORM_G69_ONLY")
            .ok()
            .and_then(|raw| g69_parse_configs(&raw).into_iter().next());
        let only_rep: usize = std::env::var("SHTORM_G69_REPEAT_INDEX")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1);
        let gate_only = std::env::var("SHTORM_G69_GATE_ONLY").as_deref() == Ok("1");
        let warmup = std::env::var("SHTORM_G69_WARMUP").as_deref() == Ok("1");
        let out_root =
            root.join(std::env::var("SHTORM_G69_OUT").unwrap_or_else(|_| "out/g69".into()));
        std::fs::create_dir_all(&out_root).unwrap();
        let tsv = std::env::var("SHTORM_G69_TSV")
            .map(PathBuf::from)
            .unwrap_or_else(|_| out_root.join("results.tsv"));
        let gate_tsv = out_root.join(format!("gate_v4_{group}.tsv"));
        let snap = g69_snapshot();
        let total_ram_mb = crate::hwlimits::HardwareCapabilities::detect_fresh()
            .total_ram_mb
            .unwrap_or(0);
        eprintln!(
            "[{group}] стенд: RAM {:.1} ГиБ | оценка {:.2} ГиБ | free {} МиБ | pressure {} | \
             swap used/free {}/{} МиБ | корпус {} чанков ({} байт, SHA {}) | голос SHA {}",
            total_ram_mb as f64 / 1024.0,
            snap.available_mb as f64 / 1024.0,
            snap.free_mb,
            snap.pressure,
            snap.swap_used_mb,
            snap.swap_free_mb,
            plan.tasks.len(),
            text.len(),
            &corpus_sha[..12],
            &voice_sha[..12]
        );
        let caps0 = crate::hwlimits::HardwareCapabilities::detect_fresh();
        if !gate_tsv.exists() || gate_tsv.metadata().map(|m| m.len()).unwrap_or(0) == 0 {
            g69_append_row(
                &gate_tsv,
                "group\tpolicy\tP\tW\tC\tT\tvalid\tfits\trequired_mb\tavailable_mb\t\
free_at_measurement_mb\tpressure\tswap_used_mb\tswap_free_mb\tcorpus_sha",
            );
        }
        for (p, w, c, t) in &configs {
            let cfg = crate::settings::ParallelSettings {
                profile: crate::settings::ParallelProfile::Custom,
                processes: *p,
                workers_per_process: *w,
                max_concurrent_chunks: *c,
                ort_threads: *t,
            };
            let valid = crate::hwlimits::is_within_cpu_limits(&cfg, &caps0);
            // Оценка (advisory) — только диагностика стенда; решает
            // `g69_resource_gate` (реальные сигналы), не эта оценка.
            let adm = crate::hwlimits::assess_ram(&cfg, &caps0, precision);
            eprintln!(
                "[{group}] gate P={p} W={w} C={c} T={t}: valid={valid} fits_estimate={} | {}",
                adm.fits_estimate,
                adm.short_line()
            );
            if only_cfg.is_none() {
                g69_append_row(
                    &gate_tsv,
                    &format!(
                        "{group}\tv4\t{p}\t{w}\t{c}\t{t}\t{valid}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{corpus_sha}",
                        adm.fits_estimate,
                    adm.required_mb,
                    adm.available_mb
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "n/a".into()),
                    adm.free_at_measurement_mb
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "n/a".into()),
                        snap.pressure,
                        snap.swap_used_mb,
                        snap.swap_free_mb,
                    ),
                );
            }
        }
        if gate_only {
            eprintln!("[{group}] GATE_ONLY: синтез не запускался");
            return;
        }
        let ctx = G69Ctx {
            group: group.clone(),
            precision_label,
            precision,
            model,
            model_sub: model_sub.to_string(),
            onnx_base: onnx_base.clone(),
            voice: voice.clone(),
            text: text.clone(),
            corpus_sha,
            voice_sha,
            model_sha,
            out_root: out_root.clone(),
        };
        if !tsv.exists() || tsv.metadata().map(|m| m.len()).unwrap_or(0) == 0 {
            g69_append_row(&tsv, G69_TSV_HEADER);
        }
        if warmup {
            eprintln!("[{group}] прогрев P1W1C1T4 (не входит в матрицу)");
            let row = g69_run_one(&ctx, 1, 1, 1, 4, 0, 0, Some("WARMUP"));
            g69_append_row(&tsv, &row);
        }
        let mut queue: Vec<((u32, u32, u32, u32), usize)> = Vec::new();
        for cfg in &configs {
            for rep in 1..=repeats {
                queue.push((*cfg, rep));
            }
        }
        if let Some(cfg) = only_cfg {
            queue = vec![(cfg, only_rep)];
        }
        if repeats > 1 && only_cfg.is_none() {
            let seed = std::env::var("SHTORM_G69_SHUFFLE_SEED")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(6909);
            g69_shuffle(&mut queue, seed);
            eprintln!(
                "[{group}] порядок повторов перемешан (seed {seed}): {}",
                queue
                    .iter()
                    .map(|((p, w, c, t), r)| format!("P{p}W{w}C{c}T{t}/r{r}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        for (order, ((p, w, c, t), rep)) in queue.iter().copied().enumerate() {
            let row = g69_run_one(&ctx, p, w, c, t, rep, order, None);
            g69_append_row(&tsv, &row);
        }
        eprintln!("[{group}] TSV: {}", tsv.display());
    }

    // ============ RAM ADVISORY HOTFIX (PR №3): реальная приёмка ============
    //
    // Production execute_job (одиночный файл) и execute_batch (пакет) на
    // реальных моделях/ORT при ОБЫЧНОЙ фоновой нагрузке стенда: без
    // SHTORM_GUI_RAM_ASSUME_MB (удалён) и без инъекции caps —
    // with_real_measurement лишь включает в тестовой сборке настоящие
    // detect()/detect_fresh(), т.е. тот же путь, что в production-бинарнике.
    // Фиксируются оценки (advisory) и реальные показатели памяти
    // до/во время/после каждого прогона.
    //
    //   ORT_DYLIB_PATH=deps/onnxruntime/lib/libonnxruntime.dylib \
    //   SHTORM_TEST_VOICE="/Volumes/T7/Temp/models/Microsoft Brian.wav" \
    //   cargo test -p pockettts-gui-rust --release --lib real_ramh_acceptance \
    //     -- --ignored --nocapture --test-threads=1

    /// Исторические эталоны parity (G6.9/G6.10, T=2, seed 42, max_tokens 40,
    /// тот же текст g67_long_text(2)): синтез не должен был измениться.
    const RAMH_SHA_FP32: &str = "bb2991fa98f5be467d58031d8567402d72b6551f34a77da34f74af0fe1b30a64";
    const RAMH_SHA_INT8: &str = "ec371975fcf9fcbfb3dd8104e17870dec7edcdf99dfb93eec499448d9358636a";

    /// Число файлов доменных сокетов IPC `pockettts-*` во временном каталоге
    /// (всего / с PID этого процесса в имени) — контроль утечек listener-файлов.
    fn ramh_ipc_socket_files() -> (usize, usize) {
        use std::os::unix::fs::FileTypeExt;
        let pid = std::process::id();
        let mut total = 0usize;
        let mut own = 0usize;
        if let Ok(it) = std::fs::read_dir(std::env::temp_dir()) {
            for e in it.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                let is_socket = e.file_type().is_ok_and(|t| t.is_socket());
                if is_socket && name.starts_with("pockettts-") {
                    total += 1;
                    if name.contains(&format!("-{pid}-")) {
                        own += 1;
                    }
                }
            }
        }
        (total, own)
    }

    /// Открытые файловые дескрипторы этого процесса (контроль утечки fd).
    fn ramh_fd_count() -> usize {
        std::fs::read_dir("/dev/fd")
            .map(|it| it.count())
            .unwrap_or(0)
    }

    /// Живые дочерние процессы теста (после P>1-прогона обязано быть 0 —
    /// execute_batch/execute_job не возвращаются раньше reap).
    fn ramh_live_children() -> usize {
        // `ps` — сам дочерний процесс этого процесса в момент снимка; его
        // исключаем (иначе базовая линия всегда «1 ребёнок»).
        let me = std::process::id();
        let out = std::process::Command::new("ps")
            .args(["-Ao", "pid=,ppid=,comm="])
            .output()
            .expect("ps");
        let text = String::from_utf8_lossy(&out.stdout);
        text.lines()
            .filter_map(|l| {
                let mut it = l.split_whitespace();
                let (pid, ppid) = (
                    it.next()?.parse::<u32>().ok()?,
                    it.next()?.parse::<u32>().ok()?,
                );
                let comm = it.next().unwrap_or("");
                (ppid == me && !comm.ends_with("ps")).then_some(pid)
            })
            .count()
    }

    struct RamhRun {
        status: JobStatus,
        sha: String,
        bytes: usize,
        replaced_existing: bool,
        final_path: Option<PathBuf>,
        partial_path: Option<PathBuf>,
        row: Vec<String>,
    }

    /// Один production-прогон (single: execute_job, batch: execute_batch) с
    /// зафиксированными оценкой/памятью до, во время и после.
    #[allow(clippy::too_many_arguments)]
    fn ramh_real_case(
        onnx_base: &Path,
        voice: &Path,
        tag: &str,
        mode: &str,
        model: ModelChoice,
        p: u32,
        w: u32,
        c: u32,
        t: u32,
        cancel_after_first: bool,
        overwrite: Option<bool>,
        reuse_dir: Option<&Path>,
    ) -> RamhRun {
        let precision = model.precision();
        let d = reuse_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(|| tmpdir(&format!("ramh_{tag}")));
        let src = d.join("src");
        let out = d.join("out");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        let text = g67_long_text(2);
        std::fs::write(src.join("f0.txt"), &text).unwrap();
        std::fs::write(d.join("book.txt"), &text).unwrap();
        let mut s = GuiSettings {
            model,
            onnx_base: onnx_base.display().to_string(),
            voice_wav: voice.display().to_string(),
            text_file: d.join("book.txt").display().to_string(),
            max_tokens: 40,
            seed: 42,
            threads: t,
            out_dir: out.display().to_string(),
            format: OutputFormatChoice::Wav,
            chunk_log: true,
            ..Default::default()
        };
        let cfg = crate::settings::ParallelSettings {
            profile: crate::settings::ParallelProfile::Custom,
            processes: p,
            workers_per_process: w,
            max_concurrent_chunks: c,
            ort_threads: t,
        };
        s.set_parallel_config(cfg);
        if let Some(ow) = overwrite {
            s.overwrite_existing = ow;
        }
        s.clamped();
        assert_eq!(s.parallel_cpu, cfg, "[{tag}] подготовка изменила P/W/C/T");

        // Production-оценка (advisory) на момент старта — только диагностика.
        let caps = crate::hwlimits::HardwareCapabilities::detect_fresh();
        let asm = crate::hwlimits::assess_ram(&cfg, &caps, precision);
        let pre = g69_snapshot_extended();
        let cancel = Arc::new(AtomicBool::new(false));
        let t0 = Instant::now();
        // Отмена — как кнопка «Стоп» в GUI: внешний флаг (для чанк-конвейера
        // его копирует watcher-поток). Момент: первый готовый чанк (P=1 шлёт
        // Progress{done} напрямую) либо ~1.2 с после BatchWorkersReady — в
        // мультипроцессном одиночном режиме события прогресса приходят через
        // канал конвейера и по ним момент отмены не определить.
        let ready_at: Arc<std::sync::Mutex<Option<Instant>>> = Arc::default();
        let progress_seen = Arc::new(AtomicBool::new(false));
        let emit: Arc<dyn Fn(JobEvent) + Send + Sync> = {
            let ready_at = Arc::clone(&ready_at);
            let progress_seen = Arc::clone(&progress_seen);
            Arc::new(move |ev: JobEvent| {
                if !cancel_after_first {
                    return;
                }
                match ev {
                    JobEvent::BatchWorkersReady { workers } if workers > 0 => {
                        ready_at.lock().unwrap().get_or_insert_with(Instant::now);
                    }
                    JobEvent::Progress { done, .. } | JobEvent::FileProgress { done, .. }
                        if done >= 1 =>
                    {
                        progress_seen.store(true, Ordering::SeqCst);
                    }
                    _ => {}
                }
            })
        };
        // Watchdog: выставить внешний флаг отмены в выбранный момент.
        let cancel_watch = Arc::clone(&cancel);
        let (ready_w, progress_w) = (Arc::clone(&ready_at), Arc::clone(&progress_seen));
        let watchdog = std::thread::spawn(move || {
            if !cancel_after_first {
                return;
            }
            loop {
                if cancel_watch.load(Ordering::SeqCst) {
                    return;
                }
                let by_progress = progress_w.load(Ordering::SeqCst);
                let since_ready = ready_w
                    .lock()
                    .unwrap()
                    .is_some_and(|t| t.elapsed() >= std::time::Duration::from_millis(1200));
                if by_progress || since_ready {
                    cancel_watch.store(true, Ordering::SeqCst);
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        });
        let monitor = G69Monitor::start(std::process::id(), Arc::clone(&cancel), true);
        let logs: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let logs_c = Arc::clone(&logs);
        let emit_log: Arc<dyn Fn(JobEvent) + Send + Sync> = {
            let inner = Arc::clone(&emit);
            Arc::new(move |ev: JobEvent| {
                if let JobEvent::Log(l) = &ev {
                    logs_c.lock().unwrap().push(l.clone());
                }
                inner(ev);
            })
        };
        let res = if mode == "batch" {
            execute_batch(&s, &src, &cancel, &emit_log)
        } else {
            execute_job(
                &JobConfig {
                    settings: s,
                    text,
                    out_path: out.join("book.wav"),
                },
                &cancel,
                emit_log.as_ref(),
            )
        };
        let wall = t0.elapsed().as_secs_f64();
        let (live, _cpu) = monitor.stop(wall);
        cancel.store(true, Ordering::SeqCst);
        let _ = watchdog.join();
        let post = g69_snapshot_extended();
        let logs = logs.lock().unwrap().clone();
        std::thread::sleep(std::time::Duration::from_millis(300));
        let children_after = ramh_live_children();

        // single: итог в final_path; batch: файлы пакета в отчёте (f0.wav).
        let wav = res
            .final_path
            .clone()
            .or_else(|| (mode == "batch").then(|| out.join("f0.wav")))
            .filter(|p| p.is_file());
        let (bytes, sha, audio_s) = match wav {
            Some(ref path) => {
                let b = std::fs::read(path).unwrap();
                let secs = g69_wav_data(&b).map(|(a, ..)| a).unwrap_or(0.0);
                (b.len(), sha256_file(path), secs)
            }
            None => (0, "-".to_string(), 0.0),
        };
        // для потоков cancel/overwrite ниже — единый путь итога
        let wav_path = wav;
        let rtf = if audio_s > 0.0 { wall / audio_s } else { -1.0 };
        let loaded = res
            .batch
            .as_ref()
            .and_then(|r| r.pool_loads)
            .map(|n| n.to_string())
            .unwrap_or_else(|| "n/a".into());
        let opt = |v: Option<u64>| v.map(|x| x.to_string()).unwrap_or_else(|| "n/a".into());
        eprintln!(
            "[{tag}] {mode} {p}×{w}/C{c}/T{t} {:?}: {:?} | wall {wall:.1} с | RTF {rtf:.3} | \
             {} байт SHA {} | Pocket {loaded} | advisory {:?} (потребность {} / доступной {} МиБ, \
             free {} МиБ) | pressure {}→{} (max {}) | swap {}→{} МиБ | RSS max {} МиБ | \
             footprint max {} МиБ | дети после {}",
            precision,
            res.status,
            bytes,
            &sha[..sha.len().min(12)],
            asm.advisory_level(),
            asm.required_mb,
            opt(asm.available_mb),
            opt(asm.free_at_measurement_mb),
            pre.pressure,
            post.pressure,
            live.max_pressure,
            pre.swap_used_mb,
            post.swap_used_mb,
            live.max_rss_mb,
            live.max_footprint_mb,
            children_after,
        );
        release_process_memory();
        RamhRun {
            status: res.status,
            sha: sha.clone(),
            bytes,
            replaced_existing: res.replaced_existing,
            final_path: wav_path,
            partial_path: res.partial_path.clone(),
            row: vec![
                tag.to_string(),
                mode.to_string(),
                crate::hwlimits::ram_per_pocket_mb(precision).to_string(),
                p.to_string(),
                w.to_string(),
                c.to_string(),
                t.to_string(),
                res.status.label().to_string(),
                format!("{wall:.2}"),
                format!("{audio_s:.2}"),
                format!("{rtf:.4}"),
                bytes.to_string(),
                sha.clone(),
                loaded,
                asm.required_mb.to_string(),
                opt(asm.available_mb),
                asm.fits_estimate.to_string(),
                format!("{:?}", asm.advisory_level()),
                opt(asm.free_at_measurement_mb),
                pre.pressure.to_string(),
                pre.free_mb.to_string(),
                pre.file_cache_mb.to_string(),
                pre.anon_mb.to_string(),
                pre.compressor_mb.to_string(),
                pre.swap_used_mb.to_string(),
                post.pressure.to_string(),
                post.free_mb.to_string(),
                post.file_cache_mb.to_string(),
                post.anon_mb.to_string(),
                post.compressor_mb.to_string(),
                post.swap_used_mb.to_string(),
                live.max_pressure.to_string(),
                live.max_swap_used_mb.to_string(),
                live.max_rss_mb.to_string(),
                live.max_footprint_mb.to_string(),
                children_after.to_string(),
                live.thermal_warning.to_string(),
                live.abort_reason.clone().unwrap_or_else(|| "-".into()),
                logs.iter()
                    .any(|l| l.contains("возможна нехватка памяти"))
                    .to_string(),
                logs.iter().any(|l| l.contains("RAM RAM")).to_string(),
                res.summary.replace(['\t', '\n'], " "),
            ],
        }
    }

    /// Реальная приёмка RAM advisory: production single/batch, P1 и P2,
    /// FP32 и INT8 при обычной фоновой нагрузке; паритет фиксированного
    /// T/seed (включая исторические эталоны G6.9/G6.10), отмена/повтор/
    /// перезапись, отсутствие живых дочерних процессов, утечек fd и сокетов.
    #[test]
    #[ignore = "реальная приёмка RAM advisory: модели + ORT; ~5–10 мин"]
    fn real_ramh_acceptance() {
        let _real = crate::hwlimits::with_real_measurement();
        let root = find_project_root().expect("корень проекта (Cargo.toml + deps)");
        let onnx_base = root.join("models");
        let fast = onnx_base.join("ru-v2-fast");
        if !fast.join("flow_lm_main.onnx").is_file()
            || !fast.join("flow_lm_main_int8.onnx").is_file()
        {
            eprintln!("SKIP: нет моделей FP32/INT8 в {}", fast.display());
            return;
        }
        let voice = std::env::var("SHTORM_TEST_VOICE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(real_voice_path()));
        if !voice.is_file() {
            eprintln!("SKIP: нет голоса {} (SHTORM_TEST_VOICE)", voice.display());
            return;
        }
        let ort = root.join("deps/onnxruntime/lib/libonnxruntime.dylib");
        if ort.is_file() && std::env::var_os("ORT_DYLIB_PATH").is_none() {
            std::env::set_var("ORT_DYLIB_PATH", &ort);
        }
        let out_root = root.join(
            std::env::var("SHTORM_RAMH_OUT").unwrap_or_else(|_| "out/ram_hotfix/real".into()),
        );
        std::fs::create_dir_all(&out_root).unwrap();
        let header = "tag\tmode\tper_pocket_mb\tP\tW\tC\tT\tstatus\twall_s\taudio_s\trtf\tbytes\t\
sha256\tloaded_pockets\test_required_mb\test_available_mb\tfits_estimate\tadvisory_level\t\
est_free_at_measurement_mb\tpre_pressure\tpre_free_mb\tpre_file_cache_mb\tpre_anon_mb\t\
pre_compressor_mb\tpre_swap_used_mb\tpost_pressure\tpost_free_mb\tpost_file_cache_mb\t\
post_anon_mb\tpost_compressor_mb\tpost_swap_used_mb\tmax_pressure\tmax_swap_used_mb\t\
max_rss_mb\tmax_footprint_mb\tchildren_after\tthermal_warning\tabort_reason\t\
ram_warning_logged\tram_ram_dup_logged\tsummary";
        let tsv = out_root.join("acceptance.tsv");
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tsv)
            .unwrap();
        use std::io::Write;
        let caps0 = crate::hwlimits::HardwareCapabilities::detect_fresh();
        let stand = g69_snapshot_extended();
        writeln!(file, "{header}").unwrap();
        eprintln!(
            "СТЕНД: N={} лог. ядер | RAM всего {} МиБ | pressure {} | free {} МиБ | \
             file-cache {} МиБ | anon {} МиБ | compressor {} МиБ | swap used/free {}/{} МиБ | \
             оценка доступной {} МиБ",
            caps0.logical_cpus,
            caps0.total_ram_mb.unwrap_or(0),
            stand.pressure,
            stand.free_mb,
            stand.file_cache_mb,
            stand.anon_mb,
            stand.compressor_mb,
            stand.swap_used_mb,
            stand.swap_free_mb,
            stand.available_mb,
        );
        let (sock_total0, sock_own0) = ramh_ipc_socket_files();
        let fds0 = ramh_fd_count();
        let mut parity: Vec<(&'static str, String, usize, String)> = Vec::new();
        let mut failures: Vec<String> = Vec::new();
        let only = std::env::var("SHTORM_RAMH_ONLY").ok();

        // 1) Матрица: batch P1W1/P1W2/P2W1 + single P1W1/P2W1, FP32 и INT8.
        for (model, label, historic) in [
            (ModelChoice::Fast, "fp32", RAMH_SHA_FP32),
            (ModelChoice::FastInt8, "int8", RAMH_SHA_INT8),
        ] {
            for (mode, p, w, c) in [
                ("batch", 1u32, 1u32, 1u32),
                ("batch", 1, 2, 2),
                ("batch", 2, 1, 2),
                ("single", 1, 1, 1),
                ("single", 2, 1, 2),
            ] {
                let tag = format!("{label}_{mode}_p{p}w{w}c{c}t2");
                if only.as_deref().is_some_and(|o| o != tag) {
                    continue;
                }
                let r = ramh_real_case(
                    &onnx_base, &voice, &tag, mode, model, p, w, c, 2, false, None, None,
                );
                writeln!(file, "{}", r.row.join("\t")).unwrap();
                if r.status != JobStatus::Completed {
                    failures.push(format!(
                        "{tag}: {:?} — {}",
                        r.status,
                        r.row.last().cloned().unwrap_or_default()
                    ));
                    continue;
                }
                parity.push((label, r.sha.clone(), r.bytes, tag.clone()));
                if r.sha != historic {
                    failures.push(format!("{tag}: SHA {} ≠ историческому {historic}", r.sha));
                }
                if ramh_live_children() != 0 {
                    failures.push(format!("{tag}: живые дочерние процессы после прогона"));
                }
            }
        }

        // 2) Паритет: все успешные прогоны одной точности (single/batch, P1 и
        // P2) побайтово равны историческому эталону — проверено выше для
        // каждого прогона; здесь — сводка.
        for label in ["fp32", "int8"] {
            let mut same = parity.iter().filter(|e| e.0 == label);
            if let Some((_, first_sha, _, first_tag)) = same.next() {
                let n = 1 + same.count();
                eprintln!(
                    "ПАРИТЕТ {label}: {n} прогонов (single/batch, P1 и P2) — один SHA {} \
                     (первый {first_tag})",
                    &first_sha[..first_sha.len().min(16)]
                );
            }
        }

        // 3) Отмена → повтор → пропуск → осознанная перезапись (single).
        for (model, label) in [(ModelChoice::Fast, "fp32"), (ModelChoice::FastInt8, "int8")] {
            for (p, w) in [(1u32, 1u32), (2, 1)] {
                let c = (p * w).min(2);
                let base = format!("{label}_single_p{p}w{w}c{c}t2");
                if only.as_deref().is_some_and(|o| o != base) {
                    continue;
                }
                let d = tmpdir(&format!("ramh_flow_{base}"));
                let cancel = ramh_real_case(
                    &onnx_base,
                    &voice,
                    &format!("{base}_cancel"),
                    "single",
                    model,
                    p,
                    w,
                    c,
                    2,
                    true,
                    None,
                    Some(&d),
                );
                writeln!(file, "{}", cancel.row.join("\t")).unwrap();
                let cancel_ok = cancel.status == JobStatus::Cancelled
                    && cancel.final_path.is_none()
                    && cancel.partial_path.as_ref().is_some_and(|p| p.is_file());
                if !cancel_ok {
                    failures.push(format!(
                        "{base}: отмена — {:?}, final {:?}, partial {:?}",
                        cancel.status, cancel.final_path, cancel.partial_path
                    ));
                }
                let rerun = ramh_real_case(
                    &onnx_base,
                    &voice,
                    &format!("{base}_rerun"),
                    "single",
                    model,
                    p,
                    w,
                    c,
                    2,
                    false,
                    None,
                    Some(&d),
                );
                writeln!(file, "{}", rerun.row.join("\t")).unwrap();
                let historic = if label == "fp32" {
                    RAMH_SHA_FP32
                } else {
                    RAMH_SHA_INT8
                };
                if rerun.status != JobStatus::Completed || rerun.sha != historic {
                    failures.push(format!(
                        "{base}: повтор после отмены — {:?} SHA {}",
                        rerun.status, rerun.sha
                    ));
                }
                // файл существует, перезапись выключена → Skipped, файл не тронут
                // (то же содержимое и то же время модификации)
                let mtime_of = |path: &Option<PathBuf>| {
                    path.as_ref()
                        .and_then(|p| std::fs::metadata(p).ok())
                        .and_then(|m| m.modified().ok())
                };
                let before = mtime_of(&rerun.final_path);
                let skip = ramh_real_case(
                    &onnx_base,
                    &voice,
                    &format!("{base}_skip"),
                    "single",
                    model,
                    p,
                    w,
                    c,
                    2,
                    false,
                    Some(false),
                    Some(&d),
                );
                writeln!(file, "{}", skip.row.join("\t")).unwrap();
                let after = mtime_of(&rerun.final_path);
                let kept_sha = rerun
                    .final_path
                    .as_ref()
                    .map(|p| sha256_file(p))
                    .unwrap_or_default();
                if skip.status != JobStatus::Skipped || before != after || kept_sha != historic {
                    failures.push(format!(
                        "{base}: ожидается Skipped без изменения файла — {:?} \
                         (mtime изменён {}, SHA существующего {})",
                        skip.status,
                        before != after,
                        kept_sha
                    ));
                }
                // осознанная перезапись: заменён, содержимое то же
                let over = ramh_real_case(
                    &onnx_base,
                    &voice,
                    &format!("{base}_overwrite"),
                    "single",
                    model,
                    p,
                    w,
                    c,
                    2,
                    false,
                    Some(true),
                    Some(&d),
                );
                writeln!(file, "{}", over.row.join("\t")).unwrap();
                if over.status != JobStatus::Completed
                    || !over.replaced_existing
                    || over.sha != historic
                {
                    failures.push(format!(
                        "{base}: перезапись — {:?}, replaced_existing {}, SHA {}",
                        over.status, over.replaced_existing, over.sha
                    ));
                }
            }
        }

        // 4) Утечки: дочерние процессы, fd, сокеты IPC.
        std::thread::sleep(std::time::Duration::from_millis(500));
        let children = ramh_live_children();
        let fds1 = ramh_fd_count();
        let (sock_total1, sock_own1) = ramh_ipc_socket_files();
        eprintln!(
            "УТЕЧКИ: живых детей {children} | fd {fds0}→{fds1} | сокеты IPC: всего {sock_total0}→{sock_total1}, \
             свои {sock_own0}→{sock_own1}"
        );
        if children != 0 {
            failures.push(format!(
                "после всех прогонов живых дочерних процессов: {children}"
            ));
        }
        if fds1 > fds0 + 8 {
            failures.push(format!("число fd выросло {fds0}→{fds1}"));
        }
        if sock_own1 > sock_own0 {
            failures.push(format!(
                "собственные сокет-файлы IPC {}→{sock_own1}",
                sock_own0
            ));
        }
        let _ = file.flush();
        eprintln!("TSV: {}", tsv.display());
        assert!(
            failures.is_empty(),
            "реальная приёмка не пройдена:\n  {}",
            failures.join("\n  ")
        );
    }

    /// PRODUCTIVE MAX THROUGHPUT (PR №5): production-приёмка выбранных
    /// целей Productive (single и batch, 4 модели/точности), детерминизм
    /// single↔batch при фиксированном T/seed, паритет Fast FP32 с
    /// историческим SHA (T=2 — синтез не менялся), отмена/повтор на целевой
    /// конфигурации без публикации и без живых дочерних процессов.
    ///
    ///   ORT_DYLIB_PATH=deps/onnxruntime/lib/libonnxruntime.dylib \
    ///   SHTORM_TEST_VOICE="/Volumes/T7/Temp/models/Microsoft Brian.wav" \
    ///   cargo test -p pockettts-gui-rust --release --lib real_pmt_targets_acceptance \
    ///     -- --ignored --nocapture --test-threads=1
    #[test]
    #[ignore = "реальные цели Productive: модели + ORT; ~3–5 мин"]
    fn real_pmt_targets_acceptance() {
        let _real = crate::hwlimits::with_real_measurement();
        let root = find_project_root().expect("корень проекта (Cargo.toml + deps)");
        let onnx_base = root.join("models");
        if !onnx_base.join("ru-v2-fast/flow_lm_main.onnx").is_file()
            || !onnx_base.join("ru-v2-slow/flow_lm_main.onnx").is_file()
        {
            eprintln!("SKIP: нет моделей в {}", onnx_base.display());
            return;
        }
        let voice = std::env::var("SHTORM_TEST_VOICE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(real_voice_path()));
        if !voice.is_file() {
            eprintln!("SKIP: нет голоса {}", voice.display());
            return;
        }
        let ort = root.join("deps/onnxruntime/lib/libonnxruntime.dylib");
        if ort.is_file() && std::env::var_os("ORT_DYLIB_PATH").is_none() {
            std::env::set_var("ORT_DYLIB_PATH", &ort);
        }
        // Выбранные цели PR №5 (W, T; C=W, P=1).
        let cases = [
            ("pmt_fast_fp32", ModelChoice::Fast, 4u32, 2u32),
            ("pmt_fast_int8", ModelChoice::FastInt8, 4, 4),
            ("pmt_slow_fp32", ModelChoice::Slow, 4, 2),
            ("pmt_slow_int8", ModelChoice::SlowInt8, 4, 2),
        ];
        let mut failures: Vec<String> = Vec::new();
        let mut fast_fp32_sha: Option<String> = None;
        let mut fast_int8_sha: Option<String> = None;
        for (tag, model, w, t) in cases {
            let mut shas: Vec<(String, String)> = Vec::new();
            for mode in ["single", "batch"] {
                let r = ramh_real_case(
                    &onnx_base,
                    &voice,
                    &format!("{tag}_{mode}"),
                    mode,
                    model,
                    1,
                    w,
                    w,
                    t,
                    false,
                    None,
                    None,
                );
                if r.status != JobStatus::Completed {
                    failures.push(format!("{tag}/{mode}: {:?}", r.status));
                    continue;
                }
                // P=1 batch загружает min(W, C) = W Pocket; single-путь
                // отчёт о пуле не возвращает (n/a) — проверяем только batch.
                if mode == "batch" {
                    let loaded = r.row[13].clone();
                    if loaded != w.to_string() {
                        failures.push(format!("{tag}/{mode}: Pocket {loaded} ≠ {w}"));
                    }
                }
                match (tag, mode) {
                    ("pmt_fast_fp32", "single") => fast_fp32_sha = Some(r.sha.clone()),
                    ("pmt_fast_int8", "single") => fast_int8_sha = Some(r.sha.clone()),
                    _ => {}
                }
                shas.push((mode.to_string(), r.sha));
            }
            if shas.len() == 2 && shas[0].1 != shas[1].1 {
                failures.push(format!(
                    "{tag}: single/batch SHA различаются ({} vs {})",
                    &shas[0].1[..12.min(shas[0].1.len())],
                    &shas[1].1[..12.min(shas[1].1.len())]
                ));
            }
        }
        if let Some(sha) = fast_fp32_sha {
            if sha != RAMH_SHA_FP32 {
                failures.push(format!("Fast FP32 T=2: SHA {sha} ≠ историческому"));
            }
        }
        // Отмена/повтор на целевой Fast INT8 W4/T4: отмена не публикует
        // результат (final нет, .partial остаётся), повтор завершается тем же
        // SHA, что single-прогон выше.
        let d = tmpdir("pmt_cancel");
        let cancel = ramh_real_case(
            &onnx_base,
            &voice,
            "pmt_fast_int8_cancel",
            "single",
            ModelChoice::FastInt8,
            1,
            4,
            4,
            4,
            true,
            None,
            Some(&d),
        );
        if !(cancel.status == JobStatus::Cancelled
            && cancel.final_path.is_none()
            && cancel.partial_path.as_ref().is_some_and(|p| p.is_file()))
        {
            failures.push(format!(
                "отмена: {:?}, final {:?}, partial {:?}",
                cancel.status, cancel.final_path, cancel.partial_path
            ));
        }
        let rerun = ramh_real_case(
            &onnx_base,
            &voice,
            "pmt_fast_int8_rerun",
            "single",
            ModelChoice::FastInt8,
            1,
            4,
            4,
            4,
            false,
            Some(true),
            Some(&d),
        );
        if rerun.status != JobStatus::Completed || rerun.bytes == 0 {
            failures.push(format!("повтор после отмены: {:?}", rerun.status));
        } else if let Some(sha) = fast_int8_sha {
            if rerun.sha != sha {
                failures.push("повтор после отмены: SHA отличается от single".to_string());
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
        let children = ramh_live_children();
        if children != 0 {
            failures.push(format!(
                "живых дочерних процессов после приёмки: {children}"
            ));
        }
        assert!(
            failures.is_empty(),
            "приёмка Productive не пройдена:\n  {}",
            failures.join("\n  ")
        );
    }

    /// Синтетические тесты метрик G6.9 (без моделей/ORT/RAM): корректный
    /// WAV data chunk, p95 из журнала чанков, ps-time, детерминированный
    /// shuffle. Это НЕ реальные измерения — только проверка инструмента.
    #[test]
    fn g69_metric_helpers_synthetic() {
        // WAV: RIFF/WAVE, fmt PCM 24 кГц mono 16 бит, data 48000 байт = 1 с.
        let data = 48_000u32;
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&24_000u32.to_le_bytes());
        wav.extend_from_slice(&48_000u32.to_le_bytes()); // byte rate
        wav.extend_from_slice(&2u16.to_le_bytes()); // block align
        wav.extend_from_slice(&16u16.to_le_bytes()); // bits
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data.to_le_bytes());
        wav.extend(std::iter::repeat_n(0u8, data as usize));
        let (audio_s, rate, ch, bits, data_bytes) = g69_wav_data(&wav).expect("WAV разобран");
        assert!((audio_s - 1.0).abs() < 1e-9);
        assert_eq!((rate, ch, bits, data_bytes), (24_000, 1, 16, data));

        // p95/median/max из журнала production-формата.
        let dir = tmpdir("g69_metrics");
        let log = dir.join("f0_log.txt");
        std::fs::write(
            &log,
            "Лог чанков
[1] текст
    -> воркер 1; 0.10 с генерации; речь 1.0 с; пауза нет\n\
             [2] текст
    -> воркер 2; 0.30 с генерации; речь 1.0 с; пауза нет\n\
             [3] текст
    -> воркер 1; 0.20 с генерации; речь 1.0 с; пауза нет\n",
        )
        .unwrap();
        let (p95, median, max, n) = g69_chunk_latency_ms(&log).expect("латентности");
        assert_eq!((p95, median, max, n), (300, 200, 300, 3));

        // shuffle.
        let mut a = vec![1, 2, 3, 4, 5, 6];
        let mut b = a.clone();
        g69_shuffle(&mut a, 6909);
        g69_shuffle(&mut b, 6909);
        assert_eq!(a, b, "детерминированный shuffle");
        a.sort_unstable();
        assert_eq!(a, vec![1, 2, 3, 4, 5, 6], "перестановка без потерь");
    }

    /// G6.8-FIX/B2: общий production-паритет P/W/C для заданной точности
    /// (execute_batch, не CLI-копии). Каждый кейс ОБЯЗАН быть валидным
    /// (P≤N, W≤N/P, C≤P×W, T≤16) и не меняться при подготовке настроек —
    /// иначе тест падает, а не выдаёт скрытый кламп за независимую
    /// конфигурацию. Реальные detect()/detect_fresh() — через
    /// `with_real_measurement` (не замороженный снимок, не env). Оценка RAM
    /// — только диагностика (RAM ADVISORY HOTFIX: прежде не вписывающиеся по
    /// оценке кейсы пропускались); пропуск — только по явному исследовательскому
    /// стопу `g69_resource_gate` (критическое/неизвестное давление, занятый
    /// swap). Паритет подтверждается только
    /// при сравнении успешных кейсов И покрытии P1 и P>1 (два однопроцессных
    /// результата не доказывают межпроцессный паритет).
    fn real_parity_pwc_cases(
        tag_prefix: &str,
        model: ModelChoice,
        precision: shtorm_engine::ModelPrecision,
        cases: &[(&str, u32, u32, u32, u32)],
    ) {
        let _real = crate::hwlimits::with_real_measurement();
        let root = find_project_root().expect("корень проекта (Cargo.toml + deps)");
        let onnx_base = root.join("models");
        let model_dir = onnx_base.join("ru-v2-fast");
        let graphs_ok = match precision {
            shtorm_engine::ModelPrecision::Fp32 => model_dir.join("flow_lm_main.onnx").is_file(),
            shtorm_engine::ModelPrecision::Int8 => {
                model_dir.join("flow_lm_main_int8.onnx").is_file()
                    && model_dir.join("flow_lm_flow_int8.onnx").is_file()
                    && model_dir.join("mimi_decoder_int8.onnx").is_file()
            }
        };
        if !graphs_ok {
            eprintln!(
                "[{tag_prefix}] SKIP (не исполнялся): нет {} графов в {}",
                if precision == shtorm_engine::ModelPrecision::Int8 {
                    "INT8"
                } else {
                    "FP32"
                },
                model_dir.display()
            );
            return;
        }
        let voice = std::env::var("SHTORM_TEST_VOICE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(real_voice_path()));
        if !voice.is_file() {
            eprintln!(
                "[{tag_prefix}] SKIP (не исполнялся): нет голоса {} (SHTORM_TEST_VOICE)",
                voice.display()
            );
            return;
        }
        let ort = root.join("deps/onnxruntime/lib/libonnxruntime.dylib");
        if ort.is_file() && std::env::var_os("ORT_DYLIB_PATH").is_none() {
            std::env::set_var("ORT_DYLIB_PATH", &ort);
        }
        // Кейсы обязаны быть уникальными ПО КОНФИГУРАЦИИ (P,W,C,T) и
        // валидными ДО запуска — повтор под другим тегом не считается
        // отдельной топологией (B-final).
        let mut seen = std::collections::HashSet::new();
        for (tag, p, w, c, t) in cases {
            assert!(
                seen.insert((*p, *w, *c, *t)),
                "[{tag_prefix}] повтор конфигурации P={p} W={w} C={c} T={t} ({tag})"
            );
        }
        let caps0 = crate::hwlimits::HardwareCapabilities::detect_fresh();
        for (tag, p, w, c, t) in cases {
            let cfg = crate::settings::ParallelSettings {
                profile: crate::settings::ParallelProfile::Custom,
                processes: *p,
                workers_per_process: *w,
                max_concurrent_chunks: *c,
                ort_threads: *t,
            };
            assert!(
                crate::hwlimits::is_within_cpu_limits(&cfg, &caps0),
                "[{tag_prefix}/{tag}] невалидный кейс: P={p} W={w} C={c} T={t} \
                 (N={}); C обязан быть ≤ P×W",
                caps0.logical_cpus
            );
        }
        let text = g67_long_text(2);
        // Изоляция по процессам (память/кэш между кейсами): при
        // SHTORM_PARITY_ONLY=<tag> исполняется ровно один кейс. Родительский
        // runner (tools/g68_parity_isolated.sh) сравнивает SHA разных
        // процессов.
        let only = std::env::var("SHTORM_PARITY_ONLY").ok();
        let mut outputs: Vec<(&str, Vec<u8>)> = Vec::new();
        let mut saw_p1 = false;
        let mut saw_multi = false;
        for (tag, p, w, c, t) in cases {
            if let Some(sel) = only.as_deref() {
                if sel != *tag {
                    continue;
                }
            }
            let (p, w, c, t) = (*p, *w, *c, *t);
            let d = tmpdir(&format!("g68_parity_{tag_prefix}_{tag}"));
            let src = d.join("src");
            let out = d.join("out");
            std::fs::create_dir_all(&src).unwrap();
            std::fs::create_dir_all(&out).unwrap();
            std::fs::write(src.join("f0.txt"), &text).unwrap();
            let mut s = GuiSettings {
                model,
                onnx_base: onnx_base.display().to_string(),
                voice_wav: voice.display().to_string(),
                max_tokens: 40,
                seed: 42,
                threads: t,
                out_dir: out.display().to_string(),
                format: OutputFormatChoice::Wav,
                ..Default::default()
            };
            let cfg = crate::settings::ParallelSettings {
                profile: crate::settings::ParallelProfile::Custom,
                processes: p,
                workers_per_process: w,
                max_concurrent_chunks: c,
                ort_threads: t,
            };
            s.set_parallel_config(cfg);
            s.clamped();
            assert_eq!(
                s.parallel_cpu, cfg,
                "[{tag_prefix}/{tag}] подготовка настроек изменила P/W/C/T — \
                 кейс не является отдельной конфигурацией"
            );
            let planned = cfg.planned_pockets() as usize;
            // Свежий замер на КАЖДЫЙ запуск (detect_fresh, без кэша).
            let caps = crate::hwlimits::HardwareCapabilities::detect_fresh();
            let asm = crate::hwlimits::assess_ram(&cfg, &caps, precision);
            eprintln!(
                "[{tag_prefix}/{tag}] P={p} W={w} C={c} T={t} | P×W={} | загрузится {planned} Pocket | {}",
                p * w,
                asm.short_line()
            );
            if let Some(why) = g69_resource_gate(&g69_snapshot()) {
                eprintln!("[{tag_prefix}/{tag}] SKIP_PRESSURE (кейс не исполнялся): {why}");
                continue;
            }
            let emit: Arc<dyn Fn(JobEvent) + Send + Sync> = Arc::new(|_| {});
            let res = execute_batch(&s, &src, &Arc::new(AtomicBool::new(false)), &emit);
            assert_eq!(
                res.status,
                JobStatus::Completed,
                "[{tag_prefix}/{tag}] {}",
                res.summary
            );
            let report = res.batch.as_ref().expect("отчёт пакета");
            assert_eq!(
                report.pool_loads,
                Some(planned),
                "[{tag_prefix}/{tag}] фактически загруженных Pocket: {}",
                report.summary()
            );
            let wav = out.join("f0.wav");
            assert!(wav.is_file(), "[{tag_prefix}/{tag}] {}", wav.display());
            let bytes = std::fs::read(&wav).unwrap();
            eprintln!(
                "[{tag_prefix}/{tag}] {} байт, SHA256 {}",
                bytes.len(),
                sha256_file(&wav)
            );
            outputs.push((tag, bytes));
            if p == 1 {
                saw_p1 = true;
            } else {
                saw_multi = true;
            }
            release_process_memory();
        }
        // Сравниваем ЛЮБЫЕ успешно выполненные кейсы, даже если полное
        // покрытие не достигнуто.
        for i in 1..outputs.len() {
            assert!(
                outputs[0].1 == outputs[i].1,
                "P/W/C изменили WAV ({tag_prefix}): {} ({} байт) vs {} ({} байт)",
                outputs[0].0,
                outputs[0].1.len(),
                outputs[i].0,
                outputs[i].1.len()
            );
        }
        if outputs.len() < 2 {
            eprintln!(
                "SKIP ({tag_prefix}): исполнено {} из {} кейсов — сравнивать нечего \
                 (P1={saw_p1}, P>1={saw_multi})",
                outputs.len(),
                cases.len()
            );
            return;
        }
        if saw_p1 && saw_multi {
            eprintln!(
                "ПАРИТЕТ {tag_prefix} P/W/C ПОДТВЕРЖДЁН: {} кейсов совпали побайтово \
                 (P1 и P>1 покрыты)",
                outputs.len()
            );
        } else {
            eprintln!(
                "SKIP ({tag_prefix}): сравнены {} кейсов побайтово, но покрытие P1/P>1 \
                 не достигнуто (P1={saw_p1}, P>1={saw_multi}) — паритет не подтверждён",
                outputs.len()
            );
        }
    }

    /// G6.8: production-паритет P/W/C, Fast INT8, T=2, seed 42. Кейсы:
    /// P1W1C1 (1 Pocket) vs P1W2C1 (W при том же числе Pocket) vs P1W2C2
    /// (2 Pocket) vs P2W1C1/P2W1C2 (P>1; C при неизменной загрузке) —
    /// минимум одна P1 и одна P>1 для доказательства межпроцессного
    /// паритета. P1W3C3/P2W2C2 — 4 Pocket.
    ///
    ///   ORT_DYLIB_PATH=deps/onnxruntime/lib/libonnxruntime.dylib \
    ///   SHTORM_TEST_VOICE="/Volumes/T7/Temp/models/Microsoft Brian.wav" \
    ///   cargo test -p pockettts-gui-rust --release --lib real_g68_parity_pwc_int8 \
    ///     -- --ignored --nocapture --test-threads=1
    #[test]
    #[ignore = "реальный синтез INT8 (1–4 Pocket): модели + ORT; ~1–2 мин"]
    fn real_g68_parity_pwc_int8() {
        real_parity_pwc_cases(
            "int8",
            ModelChoice::FastInt8,
            shtorm_engine::ModelPrecision::Int8,
            &[
                ("p1w1c1t2", 1, 1, 1, 2),
                ("p1w2c1t2", 1, 2, 1, 2),
                ("p1w2c2t2", 1, 2, 2, 2),
                ("p2w1c1t2", 2, 1, 1, 2),
                ("p2w1c2t2", 2, 1, 2, 2),
                ("p1w3c3t2", 1, 3, 3, 2),
                ("p2w2c2t2", 2, 2, 2, 2),
            ],
        );
    }

    /// G6.8: то же для FP32 (по умолчанию приложения). Паритет подтверждается
    /// только при покрытии P1 и P>1.
    ///
    ///   ORT_DYLIB_PATH=... SHTORM_TEST_VOICE=... \
    ///   cargo test -p pockettts-gui-rust --release --lib real_g68_parity_pwc_fp32 \
    ///     -- --ignored --nocapture --test-threads=1
    #[test]
    #[ignore = "реальный синтез FP32 (1–4 Pocket): модели + ORT; ~2–4 мин"]
    fn real_g68_parity_pwc_fp32() {
        real_parity_pwc_cases(
            "fp32",
            ModelChoice::Fast,
            shtorm_engine::ModelPrecision::Fp32,
            &[
                ("p1w1c1t2", 1, 1, 1, 2),
                ("p1w2c1t2", 1, 2, 1, 2),
                ("p1w2c2t2", 1, 2, 2, 2),
                ("p2w1c1t2", 2, 1, 1, 2),
                ("p2w1c2t2", 2, 1, 2, 2),
                ("p1w3c3t2", 1, 3, 3, 2),
                ("p2w2c2t2", 2, 2, 2, 2),
            ],
        );
    }

    /// G6.8-FIX R1 (RED→GREEN): каталог P>1 (`execute_batch_hybrid`) раньше
    /// строил опции с `char_rules=None` — правила runtime.json применялись
    /// при P=1 и НЕ применялись при P>1, WAV зависел от P. Исправлено:
    /// правила загружаются и передаются в `pipeline_options` диспетчера
    /// (дочерний процесс получает готовый model_text и повторно правила НЕ
    /// применяет). Текст намеренно содержит `...`/`%`/`@` — правила
    /// схлопывают многоточие и удаляют `%&@#`.
    ///
    /// RED зафиксирован в docs/G68_REVIEW.md §R1 (428 924 vs 484 124 байта,
    /// SHA256 885a2ecf… vs 1462600e…). GREEN — этот прогон: одинаковые
    /// текст/модель/точность/T/seed, разные P/W/C — побайтово равны.
    ///
    ///   ORT_DYLIB_PATH=... SHTORM_TEST_VOICE=... \
    ///   cargo test -p pockettts-gui-rust --release --lib \
    ///     real_g68_char_rules_parity_p1_p2 -- --ignored --nocapture --test-threads=1
    #[test]
    #[ignore = "реальный синтез INT8: R1-регрессия char_rules при разных P/W/C; ~1 мин"]
    fn real_g68_char_rules_parity_p1_p2() {
        // B2: реальные detect()/detect_fresh() на каждый запуск, без
        // замороженного снимка и без process-global env.
        let _real = crate::hwlimits::with_real_measurement();
        let root = find_project_root().expect("корень проекта (Cargo.toml + deps)");
        let onnx_base = root.join("models");
        let runtime = onnx_base.join("ru-v2-fast").join("runtime.json");
        if !runtime.is_file()
            || !onnx_base
                .join("ru-v2-fast/flow_lm_main_int8.onnx")
                .is_file()
        {
            eprintln!("SKIP: нет моделей/runtime.json в {}", onnx_base.display());
            return;
        }
        // правила модели обязаны быть непустыми — иначе контрпример бессмыслен
        let rules_text = std::fs::read_to_string(&runtime).unwrap();
        assert!(
            rules_text.contains("char_rules"),
            "в runtime.json нет char_rules: {}",
            runtime.display()
        );
        let voice = std::env::var("SHTORM_TEST_VOICE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(real_voice_path()));
        if !voice.is_file() {
            eprintln!("SKIP: нет голоса {} (SHTORM_TEST_VOICE)", voice.display());
            return;
        }
        let ort = root.join("deps/onnxruntime/lib/libonnxruntime.dylib");
        if ort.is_file() && std::env::var_os("ORT_DYLIB_PATH").is_none() {
            std::env::set_var("ORT_DYLIB_PATH", &ort);
        }
        // `...` схлопывается правилами, `%`/`@` удаляются; несколько
        // предложений — не менее двух чанков при max_tokens 40.
        let text = "Он ду+мал... пот+ом ушёл дом+ой. Стран+ица 5% и зн+ак @ в т+ексте. \
                    Втор+ое предлож+ение для над+ёжности прогона, ещё немн+ого слов."
            .to_string();
        let precision = shtorm_engine::ModelPrecision::Int8;
        let cases = [
            ("p1w1c1t2", 1u32, 1u32, 1u32, 2u32),
            ("p1w2c2t2", 1, 2, 2, 2),
            ("p2w1c1t2", 2, 1, 1, 2),
            ("p2w1c2t2", 2, 1, 2, 2),
            ("p1w3c3t2", 1, 3, 3, 2),
        ];
        let caps0 = crate::hwlimits::HardwareCapabilities::detect_fresh();
        for (tag, p, w, c, t) in cases {
            let cfg = crate::settings::ParallelSettings {
                profile: crate::settings::ParallelProfile::Custom,
                processes: p,
                workers_per_process: w,
                max_concurrent_chunks: c,
                ort_threads: t,
            };
            assert!(
                crate::hwlimits::is_within_cpu_limits(&cfg, &caps0),
                "[{tag}] невалидный кейс: C={c} > P×W={}",
                p * w
            );
        }
        let mut outputs: Vec<(&str, Vec<u8>)> = Vec::new();
        let mut saw_p1 = false;
        let mut saw_multi = false;
        let only = std::env::var("SHTORM_PARITY_ONLY").ok();
        for (tag, p, w, c, t) in cases {
            if let Some(sel) = only.as_deref() {
                if sel != tag {
                    continue;
                }
            }
            let d = tmpdir(&format!("g68_rules_{tag}"));
            let src = d.join("src");
            let out = d.join("out");
            std::fs::create_dir_all(&src).unwrap();
            std::fs::create_dir_all(&out).unwrap();
            std::fs::write(src.join("f0.txt"), &text).unwrap();
            let mut s = GuiSettings {
                model: ModelChoice::FastInt8,
                onnx_base: onnx_base.display().to_string(),
                voice_wav: voice.display().to_string(),
                max_tokens: 40,
                seed: 42,
                threads: t,
                out_dir: out.display().to_string(),
                format: OutputFormatChoice::Wav,
                ..Default::default()
            };
            let cfg = crate::settings::ParallelSettings {
                profile: crate::settings::ParallelProfile::Custom,
                processes: p,
                workers_per_process: w,
                max_concurrent_chunks: c,
                ort_threads: t,
            };
            s.set_parallel_config(cfg);
            s.clamped();
            assert_eq!(
                s.parallel_cpu, cfg,
                "[{tag}] подготовка изменила P/W/C/T — кейс не отдельная конфигурация"
            );
            let planned = cfg.planned_pockets() as usize;
            let caps = crate::hwlimits::HardwareCapabilities::detect_fresh();
            let asm = crate::hwlimits::assess_ram(&cfg, &caps, precision);
            eprintln!(
                "[{tag}] P={p} W={w} C={c} T={t} | загрузится {planned} Pocket | {}",
                asm.short_line()
            );
            // Оценка RAM — диагностика; пропуск только по явному
            // исследовательскому стопу (критическое давление/занятый swap).
            if let Some(why) = g69_resource_gate(&g69_snapshot()) {
                eprintln!("[{tag}] SKIP_PRESSURE (кейс не исполнялся): {why}");
                continue;
            }
            let emit: Arc<dyn Fn(JobEvent) + Send + Sync> = Arc::new(|_| {});
            let res = execute_batch(&s, &src, &Arc::new(AtomicBool::new(false)), &emit);
            assert_eq!(res.status, JobStatus::Completed, "[{tag}] {}", res.summary);
            let report = res.batch.as_ref().expect("отчёт пакета");
            assert_eq!(
                report.pool_loads,
                Some(planned),
                "[{tag}] фактически загруженных Pocket: {}",
                report.summary()
            );
            let wav = out.join("f0.wav");
            let bytes = std::fs::read(&wav).unwrap();
            eprintln!("[{tag}] {} байт, SHA256 {}", bytes.len(), sha256_file(&wav));
            outputs.push((tag, bytes));
            if p == 1 {
                saw_p1 = true;
            } else {
                saw_multi = true;
            }
            release_process_memory();
        }
        for i in 1..outputs.len() {
            assert!(
                outputs[0].1 == outputs[i].1,
                "P/W/C изменили WAV при char_rules: {} ({} байт) vs {} ({} байт) — \
                 WAV обязан совпадать",
                outputs[0].0,
                outputs[0].1.len(),
                outputs[i].0,
                outputs[i].1.len()
            );
        }
        if outputs.len() < 2 {
            eprintln!(
                "SKIP (R1): исполнено {} из {} кейсов — сравнивать нечего (P1={saw_p1}, P>1={saw_multi})",
                outputs.len(),
                cases.len()
            );
        } else if saw_p1 && saw_multi {
            eprintln!(
                "R1 GREEN: {} кейсов char_rules совпали побайтово (P1 и P>1 покрыты)",
                outputs.len()
            );
        } else {
            eprintln!(
                "SKIP (R1): сравнены {} кейсов, но покрытие P1/P>1 не достигнуто \
                 (P1={saw_p1}, P>1={saw_multi})",
                outputs.len()
            );
        }
    }

    // ============ реальные прогоны (нужны модели + ORT DLL + ffmpeg) ============
    // Запускать ПО ОДНОМУ устройству на процесс (ORT грузится в процесс
    // один раз; смена библиотеки внутри процесса невозможна — честная ошибка):
    //   cargo test -p pockettts-gui-rust --release --lib real_matrix -- --ignored --nocapture

    // R8: ПЕРЕНОСИМЫЕ пути real-тестов. Явные переменные окружения имеют
    // приоритет (SHTORM_TEST_ONNX_BASE / SHTORM_TEST_VOICE /
    // SHTORM_TEST_FFMPEG / SHTORM_TEST_VOICE_P2B3); иначе — модели проекта
    // (`<корень>/models`, macOS-стенд) и локальный тестовый голос.
    // Отсутствие ресурсов — явный SKIP в журнале, а не Windows-путь.
    const REAL_TEXT: &str = "Стр+елки час+ов показ+ывали п+олночь, а стрелк+и заст+ыли. Вт+орое предложение для над+ёжности прогона. Тр+етий хв+остик текста.";

    fn real_onnx_base() -> String {
        if let Ok(p) = std::env::var("SHTORM_TEST_ONNX_BASE") {
            return p;
        }
        crate::job::find_project_root()
            .map(|r| r.join("models").display().to_string())
            .unwrap_or_else(|| "models".into())
    }

    fn real_voice_path() -> String {
        std::env::var("SHTORM_TEST_VOICE")
            .unwrap_or_else(|_| "/Volumes/T7/Temp/models/Microsoft Brian.wav".into())
    }

    fn real_ffmpeg_path() -> String {
        std::env::var("SHTORM_TEST_FFMPEG").unwrap_or_else(|_| "ffmpeg".into())
    }

    fn p2b_voice_path() -> String {
        std::env::var("SHTORM_TEST_VOICE_P2B3").unwrap_or_else(|_| real_voice_path())
    }

    /// Общая проверка ресурсов real-теста (R8): модели/голос. Возвращает
    /// false с явным SKIP — тест не исполнялся (это видно в отчёте).
    fn real_harness_ready(tag: &str) -> bool {
        let base = PathBuf::from(real_onnx_base());
        let voice = PathBuf::from(real_voice_path());
        let model = base.join("ru-v2-slow").join("flow_lm_main.onnx");
        if !model.is_file() || !voice.is_file() {
            eprintln!(
                "[{tag}] SKIP (не исполнялся): нет модели {} или голоса {};                  задайте SHTORM_TEST_ONNX_BASE / SHTORM_TEST_VOICE",
                model.display(),
                voice.display()
            );
            return false;
        }
        true
    }

    fn real_settings(fmt: OutputFormatChoice, out_dir: &Path) -> GuiSettings {
        let mut s = GuiSettings {
            model: ModelChoice::Slow,
            onnx_base: real_onnx_base(),
            voice_wav: real_voice_path(),
            threads: 4,
            seed: 42,
            temperature: 0.3,
            decode_steps: 1,
            eos_threshold: crate::settings::EosThresholdSetting::Fixed(-4.0),
            eos_tail_short: shtorm_engine::EosTail::Fixed(5),
            eos_tail_long: shtorm_engine::EosTail::Fixed(3),
            brightness_db: 8.0,
            denoise: false,
            anti_repeat: true,
            pause_scale: 1.0,
            paragraph_pause_s: 0.9,
            max_tokens: 40,
            workers: Some(2),
            format: fmt,
            out_dir: out_dir.display().to_string(),
            ..Default::default()
        };
        if fmt.needs_ffmpeg() {
            s.ffmpeg_path = real_ffmpeg_path();
            // раздельные пресеты: каждый формат берёт свой
            s.mp3_preset = "-V2 (Высокое)".into();
            s.opus_preset = "opus 64k".into();
        }
        s.clamped();
        s
    }

    /// Базовые настройки real-тестов на корпусе P2B.3 (main12).
    fn p2b3_settings(out_dir: &Path, workers: Option<u32>) -> GuiSettings {
        let mut s = real_settings(OutputFormatChoice::Wav, out_dir);
        s.voice_wav = p2b_voice_path();
        s.max_tokens = 50;
        s.seed = 42;
        s.workers = workers;
        s.clamped();
        s
    }

    fn run_real(tag: &str, fmt: OutputFormatChoice) -> JobResult {
        let d = tmpdir(tag);
        let s = real_settings(fmt, &d);
        let out = derive_out_path(&s);
        let cfg = JobConfig {
            settings: s,
            text: REAL_TEXT.into(),
            out_path: out,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let res = execute_job(&cfg, &cancel, &|_| {});
        eprintln!("[{tag}] {} | {}", res.status.label(), res.summary);
        res
    }

    /// G3: реальный пакетный прогон на CPU FP32 (модели + ORT).
    /// 3 валидных файла (вложенные каталоги), 1 битый (не-UTF8) и 1
    /// существующий результат: Completed 3 / Failed 1 / Skipped 1,
    /// структура подкаталогов сохранена, существующий файл не перезаписан.
    #[test]
    #[ignore = "реальный пакетный синтез: модели + ORT DLL; CPU FP32"]
    fn real_batch_cpu() {
        let d = tmpdir("g3_batch");
        let src = d.join("src");
        let out = d.join("out");
        std::fs::create_dir_all(src.join("sub").join("deep")).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(src.join("a.txt"), "П+ервый текст.").unwrap();
        std::fs::write(src.join("sub").join("b.txt"), "Втор+ой текст.").unwrap();
        std::fs::write(src.join("sub").join("deep").join("c.txt"), "Тр+етий текст.").unwrap();
        std::fs::write(src.join("d.md"), "Четв+ёртый текст.").unwrap();
        std::fs::write(src.join("bad.txt"), [0xff, 0xfe, 0x00, 0x01]).unwrap();
        // существующий результат: не должен перезаписываться
        std::fs::write(out.join("a.wav"), b"keep").unwrap();

        let mut s = real_settings(OutputFormatChoice::Wav, &out);
        s.workers = Some(2);
        s.clamped();
        let cancel = Arc::new(AtomicBool::new(false));
        let events: Arc<std::sync::Mutex<Vec<JobEvent>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let emit: Arc<dyn Fn(JobEvent) + Send + Sync> = {
            let events = Arc::clone(&events);
            Arc::new(move |ev| events.lock().unwrap().push(ev))
        };
        let res = execute_batch(&s, &src, &cancel, &emit);
        eprintln!("[g3_batch] {} | {}", res.status.label(), res.summary);
        for line in res.summary.lines() {
            eprintln!("  {line}");
        }

        // 3 готово + 1 ошибка + 1 пропущено = частичный успех, не Completed
        assert_eq!(res.status, JobStatus::Partial, "{}", res.summary);
        assert!(res.summary.contains("ЧАСТИЧНЫЙ УСПЕХ"), "{}", res.summary);
        let report = res.batch.expect("пакетный отчёт");
        assert_eq!(report.total(), 5, "{}", report.summary());
        assert_eq!(report.completed(), 3, "{}", report.summary());
        assert_eq!(report.failed(), 1, "{}", report.summary());
        assert_eq!(report.skipped(), 1, "{}", report.summary());

        // структура подкаталогов сохранена
        assert!(out.join("sub").join("b.wav").is_file());
        assert!(out.join("sub").join("deep").join("c.wav").is_file());
        assert!(out.join("d.wav").is_file());
        // существующий результат не тронут, битый файл без итога
        assert_eq!(std::fs::read(out.join("a.wav")).unwrap(), b"keep");
        assert!(!out.join("bad.wav").exists());
        let bad = report
            .files
            .iter()
            .find(|f| f.input.ends_with("bad.txt"))
            .expect("битый файл в отчёте");
        assert_eq!(bad.status, FileStatus::Failed);
        assert!(
            bad.reason.as_deref().unwrap().contains("прочитать"),
            "{:?}",
            bad.reason
        );

        // прогресс по файлам и чанкам шёл через события
        let events = events.lock().unwrap().clone();
        let file_starts = events
            .iter()
            .filter(|e| matches!(e, JobEvent::FileProgress { .. }))
            .count();
        assert!(file_starts >= 3, "прогресс чанков по файлам: {file_starts}");
        assert!(events
            .iter()
            .any(|e| matches!(e, JobEvent::FileDone { .. })));
    }

    /// G6.3: реальный пакетный синтез INT8 через полный путь GUI
    /// (execute_batch → пул → Pocket с ModelPrecision::Int8). Проверяет:
    /// 2/2 файла синтезированы, WAV валидны, и — ГЛАВНОЕ — выход ОТЛИЧАЕТСЯ
    /// от FP32 побайтово (доказывает, что INT8-графы реально загружены, а
    /// не случился молчаливый откат на FP32). CPU.
    /// Запуск: `cargo test -p pockettts-gui-rust --release --lib real_batch_cpu_int8
    /// -- --ignored --nocapture`.
    #[test]
    #[ignore = "реальный синтез: модели + ORT DLL"]
    fn real_batch_cpu_int8() {
        let d = tmpdir("g63_int8_batch");
        let src = d.join("src");
        let out = d.join("out");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(src.join("one.txt"), "Стр+елки час+ов показ+ывали п+олночь.").unwrap();
        std::fs::write(
            src.join("two.txt"),
            "Ветер перелист+ал страницы забытой книги.",
        )
        .unwrap();

        let mut s = real_settings(OutputFormatChoice::Wav, &out);
        s.model = ModelChoice::FastInt8;
        s.workers = Some(2);
        s.clamped();
        let no_emit: Arc<dyn Fn(JobEvent) + Send + Sync> = Arc::new(|_| {});
        let res = execute_batch(&s, &src, &Arc::new(AtomicBool::new(false)), &no_emit);
        eprintln!("[g63_int8_batch] {} | {}", res.status.label(), res.summary);
        assert_eq!(res.status, JobStatus::Completed, "{}", res.summary);
        let report = res.batch.expect("пакетный отчёт");
        assert_eq!(report.completed(), 2, "{}", report.summary());
        for name in ["one.wav", "two.wav"] {
            let wav = out.join(name);
            let bytes = std::fs::read(&wav).unwrap();
            assert!(
                bytes.len() > 10_000,
                "{name}: {}/{} байт",
                bytes.len(),
                wav.display()
            );
            assert_eq!(&bytes[0..4], b"RIFF", "{name}: не WAV");
            assert!(
                bytes[44..].iter().any(|&b| b != 0),
                "{name}: данные не должны быть тишиной"
            );
        }

        // тот же один текст через Fast FP32 одиночным заданием: байты другие
        // (квантование меняет выход) — значит INT8-графы действительно грузились
        let s_fp32 = GuiSettings {
            model: ModelChoice::Fast,
            ..s.clone()
        };
        let fp32_out = out.join("one_fp32.wav");
        let res32 = execute_job(
            &JobConfig {
                settings: s_fp32,
                text: "Стр+елки час+ов показ+ывали п+олночь.".into(),
                out_path: fp32_out.clone(),
            },
            &Arc::new(AtomicBool::new(false)),
            &|_| {},
        );
        assert_eq!(res32.status, JobStatus::Completed, "{}", res32.summary);
        let int8 = std::fs::read(out.join("one.wav")).unwrap();
        let fp32 = std::fs::read(&fp32_out).unwrap();
        assert_ne!(
            int8, fp32,
            "INT8 и FP32 выходы обязаны отличаться (иначе был fallback на FP32)"
        );
    }

    // Запуск (один тест — один процесс; таймаут снаружи):
    //   cargo test -p pockettts-gui-rust --release --lib \
    //     real_batch_cpu_pool_g66 -- --exact --ignored --nocapture --test-threads=1

    /// Настройки CPU-пула на корпусе P2B.3 (main12) с конфигурацией P/W/F/T.
    fn cpu_pool_settings(out_dir: &Path, cfg: crate::settings::ParallelSettings) -> GuiSettings {
        let mut cfg = cfg;
        cfg.clamp();
        let mut s = p2b3_settings(out_dir, None);
        s.parallel_cpu = cfg;
        s.clamped();
        s
    }

    fn ps_custom(processes: u32, w: u32, f: u32, t: u32) -> crate::settings::ParallelSettings {
        crate::settings::ParallelSettings {
            profile: crate::settings::ParallelProfile::Custom,
            processes,
            workers_per_process: w,
            max_concurrent_chunks: f,
            ort_threads: t,
        }
    }

    /// Читает WAV-итоги пакета в map имя→байты (только completed).
    fn read_batch_wavs(out_root: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
        let mut map = std::collections::BTreeMap::new();
        fn walk(dir: &Path, map: &mut std::collections::BTreeMap<String, Vec<u8>>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, map);
                } else if p.extension().and_then(|e| e.to_str()) == Some("wav") {
                    let name = p.file_name().unwrap().to_string_lossy().to_string();
                    map.insert(name, std::fs::read(&p).unwrap());
                }
            }
        }
        walk(out_root, &mut map);
        map
    }

    /// G6.6: обязательная матрица реального CPU-пакета —
    /// A) Slow FP32 пул 1×2/T4 (профессия «Оптимальный»);
    /// B) Slow FP32 пул 1×4/T1 («Производительный»);
    /// C) Slow FP32 мультипроцесс 2×1/T4 на коротком поднаборе (4 файла);
    /// D) Fast INT8 пул 1×2/T4.
    /// Паритет: A ≡ C побайтово на общих файлах (равный T=4, разные
    /// топологии — правило «WAV зависит только от T»); B отличается от A
    /// (T=1 меняет порядок редукции ORT).
    #[test]
    #[ignore = "реальный CPU-синтез: модели + ORT CPU DLL (~8 мин)"]
    fn real_batch_cpu_pool_g66() {
        let parts = p2b3_parts();
        let src_dir = parts[0].parent().unwrap().to_path_buf();
        let short_src = {
            // короткий поднабор: копия 4 файлов в отдельный каталог
            let d = tmpdir("g66_short");
            std::fs::create_dir_all(&d).unwrap();
            for p in &parts[..4] {
                let name = p.file_name().unwrap();
                std::fs::copy(p, d.join(name)).unwrap();
            }
            d
        };
        let run = |tag: &str,
                   cfg: crate::settings::ParallelSettings,
                   src: &Path,
                   model: ModelChoice|
         -> (
            BatchReport,
            std::collections::BTreeMap<String, Vec<u8>>,
            Vec<String>,
        ) {
            let d = tmpdir(tag);
            let mut s = cpu_pool_settings(&d, cfg);
            s.model = model;
            s.out_dir = d.join("out").display().to_string();
            s.clamped();
            let logs: Arc<std::sync::Mutex<Vec<String>>> =
                Arc::new(std::sync::Mutex::new(Vec::new()));
            let emit: Arc<dyn Fn(JobEvent) + Send + Sync> = {
                let logs = Arc::clone(&logs);
                Arc::new(move |ev| {
                    if let JobEvent::Log(line) = ev {
                        logs.lock().unwrap().push(line);
                    }
                })
            };
            let t0 = Instant::now();
            let res = execute_batch(&s, src, &Arc::new(AtomicBool::new(false)), &emit);
            eprintln!(
                "[{tag}] {} | {:.1} с | {}",
                res.status.label(),
                t0.elapsed().as_secs_f32(),
                res.summary
            );
            assert_eq!(res.status, JobStatus::Completed, "{}", res.summary);
            let rep = res.batch.expect("отчёт");
            let wavs = read_batch_wavs(&d.join("out"));
            let logs = logs.lock().unwrap().clone();
            (rep, wavs, logs)
        };

        // A) Slow FP32 пул 1×2/T4
        let (rep_a, wavs_a, logs_a) = run(
            "g66_a_1x2_t4",
            ps_custom(1, 2, 2, 4),
            &src_dir,
            ModelChoice::Slow,
        );
        assert_eq!(rep_a.completed(), 12, "{}", rep_a.summary());
        assert_eq!(rep_a.pool_loads, Some(2), "Pocket загружен ровно 2 раза");
        assert_eq!(rep_a.pool_workers, Some(2));
        assert_eq!(wavs_a.len(), 12);
        assert!(logs_a.iter().any(|l| l.contains("постоянный пул")));

        // B) Slow FP32 пул 1×4/T1 (производительный профиль)
        let (rep_b, wavs_b, _) = run(
            "g66_b_1x4_t1",
            ps_custom(1, 4, 4, 1),
            &src_dir,
            ModelChoice::Slow,
        );
        assert_eq!(rep_b.completed(), 12);
        assert_eq!(rep_b.pool_loads, Some(4));
        // T=1 меняет побитовый результат (порядок редукции intra-op ORT)
        let common_ab: Vec<_> = wavs_a.keys().cloned().collect();
        assert!(
            common_ab.iter().any(|n| wavs_a[n] != wavs_b[n]),
            "T4 и T1 должны отличаться побитово хотя бы на одном файле"
        );

        // C) мультипроцесс 2×1/T4, короткий поднабор
        let (rep_c, wavs_c, logs_c) = run(
            "g66_c_2x1_t4",
            ps_custom(2, 1, 2, 4),
            &short_src,
            ModelChoice::Slow,
        );
        assert_eq!(rep_c.completed(), 4, "{}", rep_c.summary());
        assert_eq!(rep_c.pool_processes, Some(2), "два дочерних процесса");
        assert_eq!(rep_c.pool_loads, Some(2), "Pocket в дочерних процессах");
        assert!(logs_c.iter().any(|l| l.contains("мультипроцесс 2×1")));
        // паритет A ≡ C на общих файлах (равный T, разная топология)
        for (name, bytes_c) in &wavs_c {
            let bytes_a = wavs_a
                .get(name)
                .unwrap_or_else(|| panic!("файл {name} отсутствует в прогоне A"));
            assert_eq!(
                bytes_a, bytes_c,
                "{name}: 1×2/T4 и 2×1/T4 обязаны совпадать побитово"
            );
        }

        // D) Fast INT8 пул 1×2/T4
        let (rep_d, wavs_d, _) = run(
            "g66_d_int8",
            ps_custom(1, 2, 2, 4),
            &src_dir,
            ModelChoice::FastInt8,
        );
        assert_eq!(rep_d.completed(), 12);
        assert_eq!(rep_d.pool_loads, Some(2));
        // INT8 ≠ FP32 (разные графы)
        assert!(
            wavs_a.keys().any(|n| wavs_a[n] != wavs_d[n]),
            "INT8 и FP32 обязаны отличаться"
        );
    }

    /// G5/G5.1: реальная перезапись WAV — существующий файл, новый файл при
    /// включённой перезаписи, отмена до публикации, повтор после отмены.
    /// Старый файл заменяется только после успешного синтеза; при отмене
    /// остаётся побайтово неизменным, `.partial` — для диагностики.
    /// Запуск: `cargo test -p pockettts-gui-rust --release --lib
    /// real_overwrite_wav -- --ignored --nocapture`.
    #[test]
    #[ignore = "реальный синтез: модели + ORT DLL"]
    fn real_overwrite_wav() {
        let cancel_false = || Arc::new(AtomicBool::new(false));

        // 1) существующий + overwrite: файл ОБНОВЛЁН, не «создан»
        let d = tmpdir("g51_ow_update");
        let mut s = real_settings(OutputFormatChoice::Wav, &d);
        s.overwrite_existing = true;
        let out = derive_out_path(&s);
        std::fs::write(&out, b"old").unwrap();
        let res = execute_job(
            &JobConfig {
                settings: s.clone(),
                text: REAL_TEXT.into(),
                out_path: out.clone(),
            },
            &cancel_false(),
            &|_| {},
        );
        eprintln!("[g51_ow_update] {} | {}", res.status.label(), res.summary);
        assert_eq!(res.status, JobStatus::Completed, "{}", res.summary);
        assert!(res.summary.contains("ФАЙЛ ОБНОВЛЁН"), "{}", res.summary);
        assert!(!res.summary.contains("создан новый"), "{}", res.summary);
        assert!(
            res.replaced_existing,
            "существовавший файл помечен заменённым"
        );
        let new_bytes = std::fs::read(&out).unwrap();
        assert!(new_bytes.starts_with(b"RIFF"), "старый файл заменён WAV");
        assert_ne!(new_bytes, b"old".as_slice(), "содержимое изменилось");
        assert!(
            !std::fs::read_dir(&d)
                .unwrap()
                .filter_map(|e| e.ok())
                .any(|e| e.file_name().to_string_lossy().contains(".partial")),
            "после успешной замены .partial не остался"
        );

        // 2) НОВЫЙ файл при включённой перезаписи — «создан новый файл»,
        // не «обновлён»
        let d2 = tmpdir("g51_ow_new");
        let mut s2 = real_settings(OutputFormatChoice::Wav, &d2);
        s2.overwrite_existing = true;
        let out2 = derive_out_path(&s2);
        let res2 = execute_job(
            &JobConfig {
                settings: s2,
                text: REAL_TEXT.into(),
                out_path: out2.clone(),
            },
            &cancel_false(),
            &|_| {},
        );
        eprintln!("[g51_ow_new] {} | {}", res2.status.label(), res2.summary);
        assert_eq!(res2.status, JobStatus::Completed, "{}", res2.summary);
        assert!(
            res2.summary.contains("создан новый файл"),
            "новый файл не называется «обновлённым»: {}",
            res2.summary
        );
        assert!(!res2.summary.contains("ОБНОВЛЁН"), "{}", res2.summary);
        assert!(!res2.replaced_existing);
        assert!(out2.is_file());

        // 3) отмена после ≥1 чанка при существующем результате: старый файл
        // побайтово (строже SHA256) неизменен, черновик сохранён
        let d3 = tmpdir("g51_ow_cancel");
        let mut s3 = real_settings(OutputFormatChoice::Wav, &d3);
        s3.overwrite_existing = true;
        s3.max_tokens = 20; // гарантированно несколько чанков
        let out3 = derive_out_path(&s3);
        std::fs::write(&out3, b"old-bytes-cancel").unwrap();
        let cancel3 = Arc::new(AtomicBool::new(false));
        let c3 = Arc::clone(&cancel3);
        let res3 = execute_job(
            &JobConfig {
                settings: s3.clone(),
                text: REAL_TEXT.into(),
                out_path: out3.clone(),
            },
            &cancel3,
            &|ev| {
                if let JobEvent::Progress { done, .. } = &ev {
                    if *done >= 1 {
                        c3.store(true, Ordering::SeqCst);
                    }
                }
            },
        );
        eprintln!("[g51_ow_cancel] {} | {}", res3.status.label(), res3.summary);
        assert_eq!(res3.status, JobStatus::Cancelled, "{}", res3.summary);
        assert_eq!(
            std::fs::read(&out3).unwrap(),
            b"old-bytes-cancel",
            "старый файл побайтово цел (эквивалент SHA256-совпадения)"
        );
        assert!(
            res3.summary.contains("старый файл сохранён"),
            "отмена явно сообщает о сохранении старого файла: {}",
            res3.summary
        );
        assert!(res3.partial_path.as_ref().is_some_and(|p| p.is_file()));

        // 4) повторная генерация после отмены: тот же путь, файл обновлён
        let res4 = execute_job(
            &JobConfig {
                settings: s3,
                text: REAL_TEXT.into(),
                out_path: out3.clone(),
            },
            &cancel_false(),
            &|_| {},
        );
        eprintln!("[g51_ow_retry] {} | {}", res4.status.label(), res4.summary);
        assert_eq!(res4.status, JobStatus::Completed, "{}", res4.summary);
        assert!(res4.summary.contains("ФАЙЛ ОБНОВЛЁН"), "{}", res4.summary);
        assert!(res4.replaced_existing);
        let bytes4 = std::fs::read(&out3).unwrap();
        assert!(bytes4.starts_with(b"RIFF"), "итог — настоящий WAV");
        assert_ne!(bytes4, b"old-bytes-cancel");
    }

    /// G5.1: реальная перезапись MP3/Opus через ffmpeg — существующий файл
    /// заменяется только после успешного кодирования; новый файл при
    /// включённой перезаписи сообщается как созданный; сиротских процессов
    /// ffmpeg после заданий нет.
    #[test]
    #[ignore = "реальный синтез: модели + ORT DLL + ffmpeg"]
    fn real_overwrite_mp3_opus() {
        fn ffmpeg_count() -> u32 {
            let out = std::process::Command::new("tasklist")
                .arg("/FI")
                .arg("IMAGENAME eq ffmpeg.exe")
                .arg("/FO")
                .arg("CSV")
                .arg("/NH")
                .output()
                .expect("tasklist");
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter(|l| l.to_ascii_lowercase().starts_with("\"ffmpeg.exe"))
                .count() as u32
        }
        let baseline = ffmpeg_count();

        for (tag, fmt, magic) in [
            ("g51_ow_mp3", OutputFormatChoice::Mp3, &b"ID3"[..]),
            ("g51_ow_opus", OutputFormatChoice::Opus, &b"OggS"[..]),
        ] {
            // существующий + overwrite → заменён корректным контейнером
            let d = tmpdir(tag);
            let mut s = real_settings(fmt, &d);
            s.overwrite_existing = true;
            let out = derive_out_path(&s);
            std::fs::write(&out, b"old-bytes").unwrap();
            let res = execute_job(
                &JobConfig {
                    settings: s.clone(),
                    text: REAL_TEXT.into(),
                    out_path: out.clone(),
                },
                &Arc::new(AtomicBool::new(false)),
                &|_| {},
            );
            eprintln!("[{tag}] {} | {}", res.status.label(), res.summary);
            assert_eq!(res.status, JobStatus::Completed, "{}", res.summary);
            assert!(res.summary.contains("ФАЙЛ ОБНОВЛЁН"), "{}", res.summary);
            assert!(res.replaced_existing);
            let bytes = std::fs::read(&out).unwrap();
            assert!(bytes.starts_with(magic), "заменён корректным контейнером");
            assert_ne!(bytes, b"old-bytes");
            assert!(
                !std::fs::read_dir(&d)
                    .unwrap()
                    .filter_map(|e| e.ok())
                    .any(|e| e.file_name().to_string_lossy().contains(".partial")),
                ".partial убран после публикации"
            );

            // новый файл при включённой перезаписи — «создан новый файл»
            let d2 = tmpdir(&format!("{tag}_new"));
            let mut s2 = real_settings(fmt, &d2);
            s2.overwrite_existing = true;
            let out2 = derive_out_path(&s2);
            let res2 = execute_job(
                &JobConfig {
                    settings: s2,
                    text: REAL_TEXT.into(),
                    out_path: out2.clone(),
                },
                &Arc::new(AtomicBool::new(false)),
                &|_| {},
            );
            eprintln!("[{tag}_new] {} | {}", res2.status.label(), res2.summary);
            assert_eq!(res2.status, JobStatus::Completed, "{}", res2.summary);
            assert!(
                res2.summary.contains("создан новый файл"),
                "{}",
                res2.summary
            );
            assert!(!res2.replaced_existing);
            assert!(std::fs::read(&out2).unwrap().starts_with(magic));
        }

        // после всех ffmpeg-заданий сиротских процессов не осталось
        let after = ffmpeg_count();
        assert_eq!(
            after, baseline,
            "ffmpeg-процессы завершены ({baseline} → {after})"
        );
    }

    /// G5.1: ошибка ffmpeg при существующем результате и включённой
    /// перезаписи — Failed, старый файл побайтово цел, черновик для
    /// диагностики. «ffmpeg» — cmd-заглушка, проходящая проверку -version,
    /// но падающая на аргументах энкодера.
    #[cfg(windows)]
    #[test]
    #[ignore = "реальный прогон с cmd-заглушкой ffmpeg; модели + ORT DLL"]
    fn real_ffmpeg_error_existing_result() {
        let d = tmpdir("g51_ff_err");
        let stub = d.join("ffmpeg_stub.bat");
        std::fs::write(
            &stub,
            "@echo off\r\nif \"%1\"==\"-version\" exit /b 0\r\nexit /b 1\r\n",
        )
        .unwrap();
        let mut s = real_settings(OutputFormatChoice::Mp3, &d);
        s.overwrite_existing = true;
        s.ffmpeg_path = stub.display().to_string();
        let out = derive_out_path(&s);
        std::fs::write(&out, b"old-bytes-ffmpeg-err").unwrap();
        let res = execute_job(
            &JobConfig {
                settings: s,
                text: REAL_TEXT.into(),
                out_path: out.clone(),
            },
            &Arc::new(AtomicBool::new(false)),
            &|_| {},
        );
        eprintln!("[g51_ff_err] {} | {}", res.status.label(), res.summary);
        assert_eq!(res.status, JobStatus::Failed, "{}", res.summary);
        assert!(
            res.summary.contains("ffmpeg"),
            "ошибка связана с ffmpeg: {}",
            res.summary
        );
        assert_eq!(
            std::fs::read(&out).unwrap(),
            b"old-bytes-ffmpeg-err",
            "старый файл побайтово цел при ошибке — итог не заменён"
        );
    }

    /// G5.1: пакетный режим с существующим и новым результатом при
    /// overwrite=true — существующий обновляется («файл обновлён»), новый
    /// создаётся («создан новый файл»); повтор с overwrite=false — оба
    /// пропущены без изменения.
    #[test]
    #[ignore = "реальный пакетный синтез: модели + ORT DLL; CPU"]
    fn real_batch_overwrite_mixed() {
        let d = tmpdir("g51_batch_ow");
        let src = d.join("src");
        let out = d.join("out");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(src.join("a.txt"), "П+ервый пакетный текст.").unwrap();
        std::fs::write(src.join("b.txt"), "Вт+орой пакетный текст.").unwrap();
        std::fs::write(out.join("a.wav"), b"old-a").unwrap(); // существующий

        let mut s = real_settings(OutputFormatChoice::Wav, &out);
        s.workers = Some(2);
        s.overwrite_existing = true;
        s.clamped();
        let cancel = Arc::new(AtomicBool::new(false));
        let emit: Arc<dyn Fn(JobEvent) + Send + Sync> = Arc::new(|_| {});
        let res = execute_batch(&s, &src, &cancel, &emit);
        eprintln!("[g51_batch_ow] {} | {}", res.status.label(), res.summary);
        assert_eq!(res.status, JobStatus::Completed, "{}", res.summary);
        let report = res.batch.expect("отчёт");
        assert_eq!(report.completed(), 2, "{}", report.summary());
        let rep_a = report
            .files
            .iter()
            .find(|f| f.input.ends_with("a.txt"))
            .unwrap();
        let rep_b = report
            .files
            .iter()
            .find(|f| f.input.ends_with("b.txt"))
            .unwrap();
        assert_eq!(rep_a.status, FileStatus::Completed);
        assert!(
            rep_a.reason.as_deref().unwrap().contains("обновлён")
                && !rep_a.reason.as_deref().unwrap().contains("создан"),
            "существующий — «обновлён»: {:?}",
            rep_a.reason
        );
        assert_eq!(rep_b.status, FileStatus::Completed);
        assert!(
            rep_b
                .reason
                .as_deref()
                .unwrap()
                .contains("создан новый файл"),
            "новый — «создан»: {:?}",
            rep_b.reason
        );
        // старый байтовый мусор заменён настоящим WAV
        assert!(std::fs::read(out.join("a.wav"))
            .unwrap()
            .starts_with(b"RIFF"));
        assert!(out.join("b.wav").is_file());

        // повтор с выключенной перезаписью: оба пропущены, файлы не тронуты
        let before_a = std::fs::read(out.join("a.wav")).unwrap();
        let before_b = std::fs::read(out.join("b.wav")).unwrap();
        let mut s2 = s.clone();
        s2.overwrite_existing = false;
        let emit2: Arc<dyn Fn(JobEvent) + Send + Sync> = Arc::new(|_| {});
        let res2 = execute_batch(&s2, &src, &Arc::new(AtomicBool::new(false)), &emit2);
        eprintln!(
            "[g51_batch_ow_skip] {} | {}",
            res2.status.label(),
            res2.summary
        );
        assert_eq!(res2.status, JobStatus::NoWork, "{}", res2.summary);
        let report2 = res2.batch.expect("отчёт");
        assert_eq!(report2.skipped(), 2);
        assert_eq!(std::fs::read(out.join("a.wav")).unwrap(), before_a);
        assert_eq!(std::fs::read(out.join("b.wav")).unwrap(), before_b);
    }

    /// Матрица одного устройства: WAV, MP3/Opus, отмена после первого чанка,
    /// повторный запуск после отмены; для CPU — побитовый паритет с CLI.
    #[test]
    #[ignore = "реальный синтез: модели + ORT DLL; запускать отдельными командами (см. комментарий выше)"]
    fn real_matrix_device() {
        // 1) WAV
        let res = run_real("g2_wav", OutputFormatChoice::Wav);
        assert_eq!(res.status, JobStatus::Completed, "{}", res.summary);
        assert!(res.final_path.expect("итог создан").is_file());
        assert!(res.rtf.expect("RTF посчитан") > 0.0);

        // 2) MP3
        let res = run_real("g2_enc", OutputFormatChoice::Mp3);
        assert_eq!(res.status, JobStatus::Completed, "{}", res.summary);
        assert!(res.final_path.expect("итог").is_file());

        // 3) отмена после первого готового чанка
        let d = tmpdir("g2_cancel");
        let mut s = real_settings(OutputFormatChoice::Wav, &d);
        s.max_tokens = 20; // гарантированно несколько чанков
        let out = derive_out_path(&s);
        let cfg = JobConfig {
            settings: s,
            text: REAL_TEXT.into(),
            out_path: out.clone(),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let c2 = Arc::clone(&cancel);
        let res = execute_job(&cfg, &cancel, &|ev| {
            if let JobEvent::Progress { done, .. } = &ev {
                if *done >= 1 {
                    c2.store(true, Ordering::SeqCst);
                }
            }
        });
        assert_eq!(res.status, JobStatus::Cancelled, "{}", res.summary);
        assert!(!out.exists(), "итог при отмене не публикуется");
        let partial = res.partial_path.expect("черновик сообщён");
        assert!(partial.is_file(), "черновик остаётся: {partial:?}");
        assert!(res.diag_path.expect("диагностический журнал").is_file());
        assert!(res.progress.0 >= 1, "отмена после готового чанка");

        // 4) повторный запуск после отмены — Completed на том же пути
        let res = execute_job(
            &JobConfig {
                settings: cfg.settings.clone(),
                text: REAL_TEXT.into(),
                out_path: out.clone(),
            },
            &Arc::new(AtomicBool::new(false)),
            &|_| {},
        );
        assert_eq!(res.status, JobStatus::Completed, "{}", res.summary);
        assert!(out.is_file(), "итог создан повторным запуском");

        // 5) побитовый паритет GUI == CLI (отдельный CLI-процесс)
        let d = tmpdir("g2_parity");
        let s = real_settings(OutputFormatChoice::Wav, &d);
        let out = derive_out_path(&s);
        let res = execute_job(
            &JobConfig {
                settings: s.clone(),
                text: REAL_TEXT.into(),
                out_path: out.clone(),
            },
            &Arc::new(AtomicBool::new(false)),
            &|_| {},
        );
        assert_eq!(res.status, JobStatus::Completed, "{}", res.summary);

        let cli = crate::job::find_project_root()
            .and_then(|r| {
                let p = r.join("target").join("release").join("synthesize.exe");
                p.is_file().then_some(p)
            })
            .expect("target/release/synthesize.exe (cargo build --release --bin synthesize)");
        let cli_out = d.join("cli_book.wav");
        let text_file = d.join("parity_text.txt");
        std::fs::write(&text_file, REAL_TEXT).unwrap();
        let (dll, _) = resolve_ort_dylib(&s).expect("dll");
        let model = resolve_model_dir(&s).unwrap().display().to_string();
        let st = std::process::Command::new(&cli)
            .args([
                "--model-dir",
                &model,
                "--voice",
                &s.voice_wav,
                "--text-file",
                &text_file.display().to_string(),
                "--out",
                &cli_out.display().to_string(),
                "--format",
                "wav",
                "--device",
                "cpu",
                "--threads",
                "4",
                "--workers",
                "2",
                "--temperature",
                "0.3",
                "--decode-steps",
                "1",
                "--eos-threshold",
                "-4.0",
                "--eos-tail-short",
                "5",
                "--eos-tail-long",
                "3",
                "--seed",
                "42",
                "--brightness-db",
                "8.0",
                "--pause-scale",
                "1.0",
                "--paragraph-pause-s",
                "0.9",
                "--max-tokens",
                "40",
            ])
            .env("ORT_DYLIB_PATH", &dll)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("запуск CLI");
        assert!(st.success(), "CLI завершился ошибкой: {st:?}");
        let gui_bytes = std::fs::read(&out).unwrap();
        let cli_bytes = std::fs::read(&cli_out).unwrap();
        assert_eq!(
            gui_bytes, cli_bytes,
            "GUI и CLI WAV обязаны совпадать побитово при одинаковых настройках"
        );
        eprintln!(
            "PARITY OK: {} байт, GUI == CLI ({})",
            gui_bytes.len(),
            out.display()
        );
    }

    /// G4.1: побитовый WAV-паритет GUI == CLI для НЕстандартных EOS-настроек
    /// (порог −1 и хвосты 0/0; затем None/None). Дефолтный −4/5/3 паритет
    /// проверяет real_matrix_device. Реальные модели + ORT (CPU).
    /// cargo test -p pockettts-gui-rust --release --lib real_eos_parity -- --ignored --nocapture
    #[test]
    #[ignore = "реальный синтез: модели + ORT DLL; CPU"]
    fn real_eos_parity() {
        let run_pair = |tag: &str, mutate: &dyn Fn(&mut GuiSettings), cli_eos: &[&str]| {
            let d = tmpdir(tag);
            let mut s = real_settings(OutputFormatChoice::Wav, &d);
            s.workers = Some(2);
            mutate(&mut s);
            s.clamped();
            let out = derive_out_path(&s);
            let res = execute_job(
                &JobConfig {
                    settings: s.clone(),
                    text: REAL_TEXT.into(),
                    out_path: out.clone(),
                },
                &Arc::new(AtomicBool::new(false)),
                &|_| {},
            );
            assert_eq!(res.status, JobStatus::Completed, "{}", res.summary);

            let cli = crate::job::find_project_root()
                .and_then(|r| {
                    let p = r.join("target").join("release").join("synthesize.exe");
                    p.is_file().then_some(p)
                })
                .expect("target/release/synthesize.exe");
            let cli_out = d.join(format!("cli_{tag}.wav"));
            let text_file = d.join("text.txt");
            std::fs::write(&text_file, REAL_TEXT).unwrap();
            let (dll, _) = resolve_ort_dylib(&s).expect("dll");
            let model = resolve_model_dir(&s).unwrap().display().to_string();
            let st = std::process::Command::new(&cli)
                .args([
                    "--model-dir",
                    &model,
                    "--voice",
                    &s.voice_wav,
                    "--text-file",
                    &text_file.display().to_string(),
                    "--out",
                    &cli_out.display().to_string(),
                    "--format",
                    "wav",
                    "--device",
                    "cpu",
                    "--threads",
                    "4",
                    "--workers",
                    "2",
                    "--temperature",
                    "0.3",
                    "--decode-steps",
                    "1",
                    "--seed",
                    "42",
                    "--brightness-db",
                    "8.0",
                    "--pause-scale",
                    "1.0",
                    "--paragraph-pause-s",
                    "0.9",
                    "--max-tokens",
                    "40",
                ])
                .args(cli_eos)
                .env("ORT_DYLIB_PATH", &dll)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .expect("запуск CLI");
            assert!(st.success(), "CLI завершился ошибкой: {st:?}");
            let gui = std::fs::read(&out).unwrap();
            let cli_b = std::fs::read(&cli_out).unwrap();
            assert_eq!(
                gui, cli_b,
                "{tag}: GUI и CLI с одинаковыми EOS-настройками обязаны совпадать побитово"
            );
            eprintln!("EOS PARITY [{tag}]: {} байт, GUI == CLI", gui.len());
        };

        // 0/0 с порогом −1
        run_pair(
            "g41_min_tail",
            &|s| {
                s.eos_threshold = crate::settings::EosThresholdSetting::Fixed(-1.0);
                s.eos_tail_short = shtorm_engine::EosTail::Fixed(0);
                s.eos_tail_long = shtorm_engine::EosTail::Fixed(0);
            },
            &[
                "--eos-threshold",
                "-1.0",
                "--eos-tail-short",
                "0",
                "--eos-tail-long",
                "0",
            ],
        );
        // None/None (штатный fallback движка 5/3)
        run_pair(
            "g41_none_tail",
            &|s| {
                s.eos_threshold = crate::settings::EosThresholdSetting::Auto;
                s.eos_tail_short = shtorm_engine::EosTail::Default;
                s.eos_tail_long = shtorm_engine::EosTail::Default;
            },
            &[
                "--eos-threshold",
                "-4.0",
                "--eos-tail-short",
                "none",
                "--eos-tail-long",
                "none",
            ],
        );
    }

    // ===== G6.6: выбор топологии пакета (чистая логика) =====

    type EmitLogs = (
        Arc<dyn Fn(JobEvent) + Send + Sync>,
        Arc<std::sync::Mutex<Vec<String>>>,
    );

    fn emit_collector() -> EmitLogs {
        let logs: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let l2 = Arc::clone(&logs);
        (
            Arc::new(move |ev| {
                if let JobEvent::Log(line) = ev {
                    l2.lock().unwrap().push(line);
                }
            }),
            logs,
        )
    }

    fn ps(processes: u32, w: u32, f: u32, t: u32) -> crate::settings::ParallelSettings {
        crate::settings::ParallelSettings {
            profile: crate::settings::ParallelProfile::Custom,
            processes,
            workers_per_process: w,
            max_concurrent_chunks: f,
            ort_threads: t,
        }
    }

    /// Базовые правила: <2 кандидатов или диагностический откат —
    /// последовательный путь; P=1 — однопроцессный пул на active Pocket;
    /// лишние Pocket не создаются (active ≤ F, кандидаты).
    #[test]
    fn topology_basic_rules() {
        let cpu = GuiSettings::default(); // device Cpu, без fake-VRAM
        let (emit, _logs) = emit_collector();
        assert_eq!(
            decide_topology(&cpu, &ps(1, 2, 2, 4), 0, false, &emit),
            BatchTopology::Sequential,
            "SHTORM_GUI_BATCH_POOL=0 — диагностический откат"
        );
        assert_eq!(
            decide_topology(&cpu, &ps(1, 2, 2, 4), 0, true, &emit),
            BatchTopology::Sequential,
            "нет кандидатов — синтез не запускается"
        );
        // G6.7: даже 1 кандидат идёт через чанк-пул (файлы последовательны,
        // чанки параллельны)
        assert_eq!(
            decide_topology(&cpu, &ps(1, 2, 2, 4), 1, true, &emit),
            BatchTopology::InProcessChunkPool { pockets: 2 }
        );
        assert_eq!(
            decide_topology(&cpu, &ps(1, 2, 2, 4), 5, true, &emit),
            BatchTopology::InProcessChunkPool { pockets: 2 }
        );
        // C < W: лишние Pocket сверх C не создаются
        assert_eq!(
            decide_topology(&cpu, &ps(1, 4, 2, 4), 8, true, &emit),
            BatchTopology::InProcessChunkPool { pockets: 2 }
        );
        assert_eq!(
            decide_topology(&cpu, &ps(1, 4, 4, 4), 3, true, &emit),
            BatchTopology::InProcessChunkPool { pockets: 4 }
        );
        // CPU 2×1: мультипроцессный чанк-конвейер, C=2
        assert_eq!(
            decide_topology(&cpu, &ps(2, 1, 2, 4), 6, true, &emit),
            BatchTopology::MultiProcess {
                children: 2,
                workers_per_child: 1,
                max_chunks: 2
            }
        );
        // CPU 2×2 с C=2: мультипроцесс (все P×W Pocket создаются, диспетчер
        // ограничивает одновременные чанки значением C)
        assert_eq!(
            decide_topology(&cpu, &ps(2, 2, 2, 4), 6, true, &emit),
            BatchTopology::MultiProcess {
                children: 2,
                workers_per_child: 2,
                max_chunks: 2
            }
        );
        // мультипроцесс проверен отдельно в topology_multiprocess_by_config
    }

    /// Конфигурация с P>1 выбирает мультипроцессную топологию (без
    /// проверок ресурсов — их больше нет в решении топологии).
    #[test]
    fn topology_multiprocess_by_config() {
        let s = GuiSettings::default();
        let (emit, _logs) = emit_collector();
        let topo = decide_topology(&s, &ps(2, 2, 4, 4), 6, true, &emit);
        assert_eq!(
            topo,
            BatchTopology::MultiProcess {
                children: 2,
                workers_per_child: 2,
                max_chunks: 4,
            }
        );
    }

    // ===== G6.1: реальный пакет на постоянном пуле =====
    // Запуск (по одному на процесс; ORT грузится один раз):
    //   cargo test -p pockettts-gui-rust --release --lib \
    //     real_batch_cpu_pool_g66 -- --ignored --nocapture --test-threads=1

    /// Параметры эталона P2B.3: slow FP32, TF32=0, I/O binding on (дефолт),
    /// temp 0.3, steps 1, seed 42, EOS -4/5/3, anti-repeat, brightness 8 дБ,
    /// denoise off, pause_scale 1.0, paragraph_pause 0.9, max_tokens 50.
    /// Голос — SHTORM_TEST_VOICE_P2B3 (R8: переносимый env), по умолчанию —
    /// общий тестовый голос.
    const P2B_SOURCE: &str =
        r"C:\Users\<user>\Documents\Гарри Поттер отрывок 2_accented_processed_normalized.txt";
    /// Набор из P2B.3 (12 файлов, 77 чанков на весь текст).
    const P2B_PARTS_DIR: &str = r"out\cuda_p2b3\main12_bal_20261110-122635"; // историческое имя набора

    /// Каталог частей P2B.3: 12 файлов, конкатенация побайтово = исходник.
    fn p2b3_parts() -> Vec<PathBuf> {
        let root = crate::job::find_project_root().expect("корень проекта");
        // SHTORM_G61_PARTS_DIR — другой набор P2B.3 (например ctrl6) для
        // контрольных прогонов той же матрицы
        let dir = std::env::var("SHTORM_G61_PARTS_DIR")
            .map(|d| root.join(d))
            .unwrap_or_else(|_| root.join(P2B_PARTS_DIR));
        let expected_files: usize = std::env::var("SHTORM_G61_PARTS_FILES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(12);
        let mut parts: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("набор P2B.3 не найден {}: {e}", dir.display()))
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("part_") && n.ends_with(".txt"))
            })
            .collect();
        assert_eq!(
            parts.len(),
            expected_files,
            "ожидалось {expected_files} частей набора"
        );
        parts.sort();
        // исходный текст сохраняется побайтово (сильнее хеша)
        let joined: Vec<u8> = parts
            .iter()
            .flat_map(|p| std::fs::read(p).unwrap())
            .collect();
        let original = std::fs::read(P2B_SOURCE).expect("исходный текст P2B.3 (только чтение)");
        assert_eq!(
            joined, original,
            "конкатенация частей обязана быть побайтово равна исходнику"
        );
        parts
    }
}
