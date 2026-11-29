//! G6.7-C: мультипроцессный ЧАНК-конвейер.
//!
//! Диспетчер (GUI-процесс, без ONNX) владеет файлами СТРОГО ПОСЛЕДОВАТЕЛЬНО:
//! следующий TXT начинается только после терминального завершения
//! предыдущего (включая публикацию). Чанки ТЕКУЩЕГО файла распределяются
//! между постоянными Pocket дочерних процессов (P×W, создаются один раз на
//! задание и переиспользуются между файлами); PCM возвращается бинарными
//! кадрами Named Pipe (u32 LE длина + f32 LE сэмплы), упорядоченная сборка
//! аудио — у диспетчера (тот же sink/finish/publish, что в одиночном
//! режиме, семантика G5.1 сохранена).
//!
//! Ограничение C: одновременно в работе не больше `max_chunks` чанков
//! (окно предварительного планирования — ещё до +2 чанка, документировано).
//! Backpressure: буфер готовых-не-по-порядку чанков ограничен окном
//! `max_chunks + 2` — быстрые воркеры не синтезируют десятки будущих чанков
//! из-за одного медленного раннего.
//!
//! Seed: per-file seed назначает диспетчер; `say_chunk` пересеивает RNG как
//! `seed + chunk_index` — аудио чанка не зависит от того, каким Pocket или
//! процессом он выполнен (побитовый паритет, P2B.2 §11).

use anyhow::{bail, Result};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use crate::hybrid::denoise_from_tag;
use app_core::pipeline::DenoiseReport;
use app_core::pipeline::{build_file_tasks, PipelineOptions, RunStatus, StreamOutcome};
use app_core::sink::make_sink_with_overwrite;
use shtorm_engine::POCKET_RATE;

use crate::batch::{FileReport, FileStatus};
use crate::hybrid::{send_cmd, ChildEvent, Cmd, Ev, HybridJob, SpawnedChild, TestFaults};
use crate::job::{output_format, JobConfig, JobEvent};
use crate::settings::GuiSettings;

/// Окно предварительного планирования поверх C: фидер может выдать чанки с
/// индексами до `next_emit + max_chunks + PREPLAN`. Ограничено — обходить
/// лимит C нельзя (в работе одновременно всё равно ≤ C).
const PREPLAN: u64 = 2;
/// Ожидание событий в основном цикле (реакция на отмену/таймауты).
const POLL: Duration = Duration::from_millis(200);

/// Параметры мультипроцессного чанк-прогона.
pub struct ChunkPipeParams {
    pub settings: GuiSettings,
    /// Опции конвейера (модель/голоса/EOS/…; threads = T конфигурации).
    pub opts: PipelineOptions,
    /// Файлы в порядке выполнения (строго последовательно).
    pub jobs: Vec<HybridJob>,
    /// Полное число позиций плана (для событий K/N: `job.pos` — позиция в
    /// плане, включая пропущенные preflight файлы). `jobs.len()` может быть
    /// меньше — тогда счётчик «K/N» не превышает N (R26).
    pub total_files: usize,
    pub workers_per_child: usize,
    pub children: usize,
    /// Предел C — одновременно синтезируемых чанков текущего файла.
    pub max_chunks: usize,
    pub fake: bool,
    /// Тестовое внедрение по индексу процесса (пусто в production).
    pub test: Vec<TestFaults>,
}

/// Итог чанк-прогона: отчёты по позициям jobs + диагностика пула.
#[derive(Debug)]
pub struct ChunkPipeOutcome {
    pub reports: Vec<Option<FileReport>>,
    pub pocket_loads: usize,
    pub workers_ready: usize,
    pub children_spawned: usize,
    /// Сколько дочерних процессов дождались (reap) в shutdown — включая
    /// помеченных мёртвыми и принудительно завершённых. `== children_spawned`
    /// означает: осиротевших процессов этого задания не осталось (R27).
    pub children_reaped: usize,
}

/// Драйвер чанк-конвейера (выполняется в потоке задания GUI).
pub struct ChunkPipeDriver<'a> {
    pub params: &'a ChunkPipeParams,
    pub cancel: Arc<AtomicBool>,
    /// Запуск дочернего процесса (продакшн: spawn_child_process; тесты —
    /// тестовый харнесс).
    pub spawn: &'a dyn Fn(usize) -> Result<SpawnedChild>,
    pub emit: &'a Arc<dyn Fn(JobEvent) + Send + Sync>,
    /// Вызывается ОДИН раз, когда инициализация процессов устоялась.
    pub init_settled: &'a dyn Fn(usize),
    pub watchdog: Duration,
    pub startup_timeout: Duration,
    pub write_timeout: Duration,
}

struct WState {
    ci: usize,
    wid: usize,
    ready: bool,
    alive: bool,
    /// Индекс чанка текущего файла в работе у этого воркера.
    /// (pos файла, индекс чанка): ошибка/остановка воркера относится только
    /// к тому файлу, чей чанк был реально назначен (R26-подобная защита от
    /// ложного Failed следующего файла).
    busy: Option<(usize, u64)>,
}

/// D-final: событие WorkerError/Stopped относится к текущему файлу только
/// если busy-чанк этого воркера принадлежит именно ему. Позднее событие
/// предыдущего файла не должно помечать Failed следующий.
fn busy_matches_file(busy: Option<(usize, u64)>, pos: usize) -> bool {
    busy.is_some_and(|(p, _)| p == pos)
}

struct ChildProc {
    child: std::process::Child,
    writer: Arc<crate::ipc::PipeEnd>,
    /// Поток-передатчик событий: завершается по EOF/ошибке канала.
    /// Дожидаемся его после фактического завершения процесса (R21: не
    /// оставляем «висящих» reader-потоков).
    fwd: Option<std::thread::JoinHandle<()>>,
}

impl ChildProc {
    fn send(&self, cmd: &Cmd) -> Result<()> {
        send_cmd(&self.writer, cmd)
    }
}

/// Последняя линия обороны: если конвейер вышел по ошибке/панике раньше
/// `shutdown_all`, собственный дочерний процесс всё равно завершается и
/// reap'ается (kill только СВОЕГО `Child`, чужие PID не адресуются).
impl Drop for ChildProc {
    fn drop(&mut self) {
        // Страховка на ошибках/панике: kill + ОГРАНИЧЕННОЕ ожидание, чтобы
        // Drop не завис навсегда (unkillable/D-state). После таймаута Child
        // отпускается без reap — это остаточная граница, задокументированная
        // в shutdown_all; в нормальном пути процесс уже дождан.
        match self.child.try_wait() {
            Ok(Some(_)) => {}
            _ => {
                let _ = self.child.kill();
                let deadline = Instant::now() + Duration::from_secs(2);
                while Instant::now() < deadline {
                    match self.child.try_wait() {
                        Ok(Some(_)) | Err(_) => break,
                        Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                    }
                }
            }
        }
        if let Some(h) = self.fwd.take() {
            if h.is_finished() {
                let _ = h.join();
            } else {
                drop(h); // не блокируем drop бесконечно
            }
        }
    }
}

/// Запуск мультипроцессного чанк-конвейера.
pub fn run_chunk_pipeline(d: &ChunkPipeDriver) -> Result<ChunkPipeOutcome> {
    let children = d.params.children;
    let wpc = d.params.workers_per_child;
    anyhow::ensure!(children >= 1, "чанк-конвейер требует минимум 1 процесс");
    anyhow::ensure!(!d.params.jobs.is_empty(), "чанк-конвейер без файлов");
    let total_jobs = d.params.jobs.len();
    // R26: K/N в событиях — позиции ПЛАНА (включая пропущенные preflight
    // файлы); jobs.len() может быть меньше, и «4/3» недопустимо.
    let total_positions = d.params.total_files.max(total_jobs);

    // R23: отмена ДО старта не спавнит процессы и не грузит P×W Pocket.
    // Проверка стоит после валидации параметров и до первого spawn.
    if d.cancel.load(Ordering::SeqCst) {
        let mut reports: Vec<Option<FileReport>> = Vec::with_capacity(total_jobs);
        for job in &d.params.jobs {
            let r = FileReport::skipped(
                &crate::batch::BatchFile {
                    input: job.input.clone(),
                    relative: job.relative.clone(),
                },
                Some(job.out.clone()),
                "отменено до запуска — процессы и модели не загружались",
            );
            (d.emit)(JobEvent::FileDone {
                index: job.pos + 1,
                total: total_positions,
                report: Box::new(r.clone()),
            });
            reports.push(Some(r));
        }
        return Ok(ChunkPipeOutcome {
            reports,
            pocket_loads: 0,
            workers_ready: 0,
            children_spawned: 0,
            children_reaped: 0,
        });
    }

    // --- запуск процессов: спавнер (с Job Object) передаёт драйвер;
    // FAIL-CLOSED-проверка Job Object — на стороне вызывающего, как G6.2.1 ---

    let mut procs: Vec<Option<ChildProc>> = Vec::with_capacity(children);
    let (tx, rx) = mpsc::channel::<(usize, ChildEvent)>();
    let mut spawned_count = 0usize;
    let mut pocket_loads = 0usize;
    let mut workers_ready = 0usize;
    let mut workers: Vec<WState> = Vec::with_capacity(children * wpc);
    #[allow(clippy::needless_range_loop)]
    for ci in 0..children {
        for wid in 0..wpc {
            workers.push(WState {
                ci,
                wid,
                ready: false,
                alive: true,
                busy: None,
            });
        }
    }
    let mut child_alive = vec![false; children];
    let mut last_seen = vec![Instant::now(); children];
    let startup_deadline = vec![Instant::now() + d.startup_timeout; children];
    let mut cancel_sent = false;

    let mut init_failure: Option<String> = None;
    // индекс ci адресует несколько параллельных векторов состояния
    #[allow(clippy::needless_range_loop)]
    for ci in 0..children {
        match (d.spawn)(ci) {
            Ok(mut sp) => {
                sp.writer.set_write_timeout(d.write_timeout);
                let init = Cmd::Init {
                    settings: d.params.settings.clone(),
                    workers: wpc,
                    fake: d.params.fake,
                    // тестовое внедрение адресуется процессу по индексу;
                    // в production список пуст → Default (боевое поведение)
                    test: d.params.test.get(ci).cloned().unwrap_or_default(),
                };
                if let Err(e) = send_cmd(&sp.writer, &init) {
                    kill_and_reap(&mut sp.child, d, ci);
                    init_failure = Some(format!("процесс {ci}: init не доставлен: {e:#}"));
                    break;
                }
                let child = sp.child;
                let writer = Arc::clone(&sp.writer);
                let events = sp.events;
                let tx = tx.clone();
                let fwd = std::thread::spawn(move || {
                    for ev in events {
                        if tx.send((ci, ev)).is_err() {
                            break;
                        }
                    }
                });
                procs.push(Some(ChildProc {
                    child,
                    writer,
                    fwd: Some(fwd),
                }));
                child_alive[ci] = true;
                spawned_count += 1;
            }
            Err(e) => {
                init_failure = Some(format!("процесс {ci}: {e:#}"));
                procs.push(None);
                break;
            }
        }
    }
    // добиваем незапущенные слоты, чтобы индексация совпадала
    while procs.len() < children {
        procs.push(None);
    }
    if let Some(reason) = init_failure {
        shutdown_all(&mut procs, &mut child_alive, d);
        bail!("чанк-конвейер не запущен: {reason}");
    }
    drop(tx);

    // --- ожидание готовности пула (устойчивая инициализация G6.2.1) ---
    let start_wait = Instant::now();
    loop {
        let can_init = (0..children).any(|ci| {
            child_alive[ci]
                && (0..children * wpc)
                    .any(|wi| workers[wi].ci == ci && workers[wi].alive && !workers[wi].ready)
        });
        let any_ready = workers.iter().any(|w| w.alive && w.ready);
        if !can_init || (any_ready && start_wait.elapsed() > Duration::from_secs(2)) {
            break;
        }
        match rx.recv_timeout(POLL) {
            Ok((ci, ev)) => {
                handle_pool_event(
                    &ev,
                    ci,
                    &mut workers,
                    &mut child_alive,
                    &mut last_seen,
                    &mut pocket_loads,
                    &mut workers_ready,
                    d,
                );
                if matches!(ev, ChildEvent::Closed(_)) {
                    mark_child_dead(ci, &mut workers, &mut child_alive);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        // startup timeout: процесс без готовых воркеров слишком молчалив
        for ci in 0..children {
            if child_alive[ci] && Instant::now() > startup_deadline[ci] {
                let has_ready = workers.iter().any(|w| w.ci == ci && w.ready);
                if !has_ready {
                    (d.emit)(JobEvent::Log(format!(
                        "ВНИМАНИЕ: процесс {ci}: startup timeout — процесс завершается"
                    )));
                    if let Some(Some(p)) = procs.get_mut(ci) {
                        kill_and_reap(&mut p.child, d, ci);
                    }
                    child_alive[ci] = false;
                    mark_child_dead(ci, &mut workers, &mut child_alive);
                }
            }
        }
    }
    (d.init_settled)(workers_ready);
    let mut reports: Vec<Option<FileReport>> = (0..total_jobs).map(|_| None).collect();

    if workers.iter().filter(|w| w.alive && w.ready).count() == 0 {
        (d.emit)(JobEvent::Log(
            "ВНИМАНИЕ: ни один воркер мультипроцессного пула не готов — файлы завершатся \
             ошибкой"
                .into(),
        ));
        for (ji, job) in d.params.jobs.iter().enumerate() {
            reports[ji] = Some(FileReport::failed(
                &crate::batch::BatchFile {
                    input: job.input.clone(),
                    relative: job.relative.clone(),
                },
                Some(job.out.clone()),
                "мультипроцессный пул не запущен: ни один воркер не готов",
            ));
        }
        shutdown_all(&mut procs, &mut child_alive, d);
        let mut reaped = 0usize;
        for p in procs.iter_mut().flatten() {
            if matches!(p.child.try_wait(), Ok(Some(_))) {
                reaped += 1;
            }
        }
        return Ok(ChunkPipeOutcome {
            reports,
            pocket_loads,
            workers_ready,
            children_spawned: spawned_count,
            children_reaped: reaped,
        });
    }

    // --- строго последовательная обработка файлов ---
    let mut stopped = false;
    for (ji, job) in d.params.jobs.iter().enumerate() {
        if stopped || d.cancel.load(Ordering::SeqCst) {
            stopped = true;
            let r = FileReport::skipped(
                &crate::batch::BatchFile {
                    input: job.input.clone(),
                    relative: job.relative.clone(),
                },
                Some(job.out.clone()),
                "отменено до запуска",
            );
            (d.emit)(JobEvent::FileDone {
                index: job.pos + 1,
                total: total_positions,
                report: Box::new(r.clone()),
            });
            reports[ji] = Some(r);
            continue;
        }
        let live_workers = workers.iter().filter(|w| w.alive && w.ready).count();
        if live_workers == 0 {
            let r = FileReport::failed(
                &crate::batch::BatchFile {
                    input: job.input.clone(),
                    relative: job.relative.clone(),
                },
                Some(job.out.clone()),
                "пул недостоверен: все воркеры дочерних процессов погибли — файл не запускался",
            );
            (d.emit)(JobEvent::FileDone {
                index: job.pos + 1,
                total: total_positions,
                report: Box::new(r.clone()),
            });
            reports[ji] = Some(r);
            stopped = true;
            continue;
        }
        let report = run_one_file(
            d,
            &rx,
            &mut procs,
            &mut workers,
            &mut child_alive,
            &mut last_seen,
            ji,
            job,
            &mut pocket_loads,
            &mut workers_ready,
            &mut cancel_sent,
        );
        let was_cancel = report.status == FileStatus::Cancelled;
        (d.emit)(JobEvent::Log(format!(
            "[{}/{}] {}",
            job.pos + 1,
            total_positions,
            report.line()
        )));
        (d.emit)(JobEvent::FileDone {
            index: job.pos + 1,
            total: total_positions,
            report: Box::new(report.clone()),
        });
        reports[ji] = Some(report);
        if was_cancel || d.cancel.load(Ordering::SeqCst) {
            stopped = true;
        }
    }

    // --- контролируемое завершение своих дочерних процессов ---
    let children_reaped = shutdown_all(&mut procs, &mut child_alive, d);
    Ok(ChunkPipeOutcome {
        reports,
        pocket_loads,
        workers_ready,
        children_spawned: spawned_count,
        children_reaped,
    })
}

/// Обработка события фазы инициализации пула (до файлов).
#[allow(clippy::too_many_arguments)]
fn handle_pool_event(
    ev: &ChildEvent,
    ci: usize,
    workers: &mut [WState],
    child_alive: &mut [bool],
    last_seen: &mut [Instant],
    pocket_loads: &mut usize,
    workers_ready: &mut usize,
    d: &ChunkPipeDriver,
) {
    last_seen[ci] = Instant::now();
    if let ChildEvent::Msg(Ev::Started { pid }) = ev {
        (d.emit)(JobEvent::Log(format!(
            "процесс {ci}: подключился (pid {pid})"
        )));
        return;
    }
    let ChildEvent::Msg(ev) = ev else {
        return;
    };
    match ev {
        Ev::PocketLoaded { worker, load_ms } => {
            *pocket_loads += 1;
            (d.emit)(JobEvent::Log(format!(
                "процесс {ci}: Pocket воркера {worker} загружен за {load_ms} мс"
            )));
        }
        Ev::Ready { worker } => {
            if let Some(w) = workers
                .iter_mut()
                .find(|w| w.ci == ci && w.wid == *worker && !w.ready)
            {
                w.ready = true;
                *workers_ready += 1;
            }
        }
        Ev::WorkerError { worker, error } => {
            (d.emit)(JobEvent::Log(format!(
                "ВНИМАНИЕ: процесс {ci}, воркер {worker}: {error}"
            )));
            for w in workers
                .iter_mut()
                .filter(|w| w.ci == ci && w.wid == *worker)
            {
                w.alive = false;
                w.ready = false;
            }
        }
        Ev::Stopped { worker } => {
            // R21: Stopped — завершение ОДНОГО воркера (в т.ч. после ошибки
            // движка); процесс продолжает жить и обслуживать остальные
            // воркеры. Мёртвым помечается только этот воркер.
            for w in workers
                .iter_mut()
                .filter(|w| w.ci == ci && w.wid == *worker)
            {
                w.alive = false;
                w.ready = false;
                w.busy = None;
            }
        }
        Ev::Exiting => mark_child_dead(ci, workers, child_alive),
        _ => {}
    }
}

fn mark_child_dead(ci: usize, workers: &mut [WState], child_alive: &mut [bool]) {
    child_alive[ci] = false;
    for w in workers.iter_mut().filter(|w| w.ci == ci) {
        w.alive = false;
        w.ready = false;
        w.busy = None;
    }
}

/// Ограниченное ожидание выхода ПОСЛЕ kill: только `try_wait` polling,
/// никакого блокирующего `Child::wait()`. Возвращает статус, если выход
/// подтверждён; None — за timeout (процесс может быть unkillable/D-state).
fn poll_exit(
    child: &mut std::process::Child,
    timeout: Duration,
) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return None,
        }
    }
}

/// Kill своего Child и ограниченно дождаться выхода (не блокирующий wait).
/// false — завершение НЕ подтверждено (не считать reaped).
fn kill_and_reap(child: &mut std::process::Child, d: &ChunkPipeDriver, ci: usize) -> bool {
    if let Ok(Some(_)) = child.try_wait() {
        return true; // уже вышел — reap не нужен
    }
    if let Err(e) = child.kill() {
        (d.emit)(JobEvent::Log(format!(
            "ВНИМАНИЕ: процесс {ci}: kill не удался: {e}"
        )));
    }
    match poll_exit(child, Duration::from_secs(2)) {
        Some(_) => true,
        None => {
            (d.emit)(JobEvent::Log(format!(
                "ВНИМАНИЕ: процесс {ci} не подтверждён завершённым за 2 с после kill —                  остаётся вне гарантии «осиротевших нет»"
            )));
            false
        }
    }
}

/// Ограниченный join reader-потока: не блокируем задание бесконечно.
/// false — поток не завершился за timeout и отсоединён (лог у вызывающего).
fn join_bounded_detached(h: &mut Option<std::thread::JoinHandle<()>>, timeout: Duration) -> bool {
    let Some(handle) = h.as_ref() else {
        return true;
    };
    let deadline = Instant::now() + timeout;
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if let Some(h) = h.take() {
        let _ = h.join();
    }
    true
}

/// Послать Shutdown живым детям, дождаться выхода (убить свой PID по
/// таймауту — осиротевших процессов не остаётся; KILL_ON_JOB_CLOSE —
/// страховка на случай гибели GUI). R21: wait/reap выполняется для ВСЕХ
/// созданных процессов, включая помеченных мёртвыми событиями — процесс
/// мог остаться живым (например, после `Stopped` одного воркера), и его
/// нельзя терять из виду. Возвращает число фактически дождавшихся процессов.
fn shutdown_all(
    procs: &mut [Option<ChildProc>],
    child_alive: &mut [bool],
    d: &ChunkPipeDriver,
) -> usize {
    // Shutdown — всем, кто ещё считается живым; мёртвым он безвреден
    // (канал уже закрыт), но отправляется и им: процесс мог быть помечен
    // мёртвым по событию воркера и всё ещё ждать команды.
    for p in procs.iter().flatten() {
        let _ = p.send(&Cmd::Shutdown);
    }
    let deadline = Instant::now() + crate::hybrid::CHILD_EXIT_TIMEOUT;
    // finished[ci] — процесс ПОДТВЕРЖДЁННО дождан (try_wait/wait вернули
    // статус). Ошибка kill/wait НЕ считается завершением (B-recheck).
    let mut finished = vec![false; procs.len()];
    loop {
        let mut pending = false;
        for (ci, p) in procs.iter_mut().enumerate() {
            let Some(p) = p else { continue };
            match p.child.try_wait() {
                Ok(Some(_)) => {
                    finished[ci] = true;
                    child_alive[ci] = false;
                }
                Ok(None) => {
                    if Instant::now() > deadline {
                        (d.emit)(JobEvent::Log(format!(
                            "ВНИМАНИЕ: дочерний процесс {ci} не завершился — завершается \
                             принудительно"
                        )));
                        if kill_and_reap(&mut p.child, d, ci) {
                            finished[ci] = true;
                            child_alive[ci] = false;
                        }
                    } else {
                        pending = true;
                    }
                }
                Err(e) => {
                    // Не наш child/состояние неизвестно: kill+wait могут быть
                    // бессмысленны, но пробуем; без подтверждения не считаем
                    // процесс завершённым.
                    (d.emit)(JobEvent::Log(format!(
                        "ВНИМАНИЕ: процесс {ci}: try_wait: {e} — состояние неизвестно"
                    )));
                    if kill_and_reap(&mut p.child, d, ci) {
                        finished[ci] = true;
                        child_alive[ci] = false;
                    }
                }
            }
        }
        if !pending || Instant::now() > deadline + Duration::from_secs(1) {
            break;
        }
        std::thread::sleep(POLL);
    }
    // Reader-потоки завершаются по EOF после смерти процесса. Join — только
    // для ПОДТВЕРЖДЁННО завершённых процессов; иначе поток отсоединяется
    // (bounded: не блокируем задание вечно). Остаточная граница: процесс,
    // который не удалось дождаться (D-state/аномалия прав), и его reader
    // выходят за гарантию; это явно логируется выше.
    for (ci, p) in procs.iter_mut().enumerate() {
        let Some(p) = p else { continue };
        let mut fwd = p.fwd.take();
        if fwd.is_some() && !join_bounded_detached(&mut fwd, Duration::from_secs(2)) {
            (d.emit)(JobEvent::Log(format!(
                "ВНИМАНИЕ: процесс {ci}: reader-поток не завершился за 2 с — отсоединён"
            )));
            drop(fwd);
        }
    }
    finished.iter().filter(|f| **f).count()
}

/// Готовый чанк в буфере диспетчера.
struct Buffered {
    pcm: Vec<f32>,
    pause_s: Option<f32>,
    denoise: String,
}

/// Один файл: чанки → пул → упорядоченная запись в sink → публикация.
/// Фазы G5.1: Generating при синтезе чанков, Finalizing/Publishing — у
/// диспетчера (тот же sink, что в однопроцессных путях).
#[allow(clippy::too_many_arguments)]
fn run_one_file(
    d: &ChunkPipeDriver,
    rx: &mpsc::Receiver<(usize, ChildEvent)>,
    procs: &mut [Option<ChildProc>],
    workers: &mut [WState],
    child_alive: &mut [bool],
    last_seen: &mut [Instant],
    _ji: usize,
    job: &HybridJob,
    pocket_loads: &mut usize,
    workers_ready: &mut usize,
    cancel_sent: &mut bool,
) -> FileReport {
    let total_files = d.params.jobs.len();
    let k = job.pos + 1;
    let file = crate::batch::BatchFile {
        input: job.input.clone(),
        relative: job.relative.clone(),
    };
    let fail = |msg: String| FileReport::failed(&file, Some(job.out.clone()), msg);

    // чтение текста — ошибка файла (движок не при чём)
    let text = match std::fs::read_to_string(&job.input) {
        Ok(t) => t,
        Err(e) => {
            return fail(format!("прочитать {}: {e}", job.input.display()));
        }
    };

    // повторная проверка безопасности пути — ПЕРЕД созданием sink (G6.2 §10)
    let model_dir = Path::new(&d.params.opts.model_dir).to_path_buf();
    if let Err(e) = crate::job::ensure_output_path_safe(&d.params.settings, &job.out, &model_dir) {
        return fail(format!("{e:#}"));
    }
    let s = &d.params.settings;
    let existed_before = job.out.exists();
    let ffmpeg_path = if s.ffmpeg_path.trim().is_empty() {
        None
    } else {
        Some(crate::resources::resolve_user_path(&s.ffmpeg_path))
    };
    let preset = s.preset_for_format();
    let sink = match make_sink_with_overwrite(
        &job.out,
        24_000,
        output_format(s.format),
        preset,
        ffmpeg_path.as_deref(),
        s.overwrite_existing,
    ) {
        Ok(sink) => sink,
        Err(e) => return fail(format!("{e:#}")),
    };
    let mut sink = sink;
    let partial_path = sink.partial_path();

    // план чанков — тот же код, что в однопроцессном конвейере
    let mut file_opts = d.params.opts.clone();
    if file_opts.seed.is_none() {
        file_opts.seed = Some(app_core::pool::SeedPolicy::Random.resolve());
    }
    let seed = file_opts.seed.unwrap();
    let file_plan = match build_file_tasks(&text, &file_opts) {
        Ok(t) => t,
        Err(e) => return fail(format!("{e:#}")),
    };
    let tasks = file_plan.tasks;
    let total = tasks.len() as u64;

    (d.emit)(JobEvent::FileStarted {
        index: k,
        total: total_files,
        input: job.input.clone(),
        output: job.out.clone(),
    });
    (d.emit)(JobEvent::Log(format!(
        "[{k}/{total_files}] запуск: {} → {} | чанк-конвейер {}×{} (C={})",
        job.input.display(),
        job.out.display(),
        d.params.children,
        d.params.workers_per_child,
        d.params.max_chunks
    )));
    (d.emit)(JobEvent::FilePhase {
        index: k,
        phase: crate::job::JobPhase::Generating,
    });

    let mut next_assign: u64 = 0;
    let mut next_emit: u64 = 0;
    let mut buffer: HashMap<u64, Buffered> = HashMap::new();
    // строки журнала чанков: тексты из плана, метрики собирает диспетчер
    // (воркер/время от выдачи до готовности/заметка о перегенерации)
    let mut log_rows: Vec<Option<app_core::pipeline::ChunkLogRow>> = vec![None; tasks.len()];
    let mut assigned_at: HashMap<u64, (std::time::Instant, usize)> = HashMap::new();
    let mut file_err: Option<String> = None;
    let mut sink_err: Option<String> = None;
    let mut done_count = 0usize;
    let mut denoise = DenoiseReport::default();
    let window = d.params.max_chunks as u64 + PREPLAN;
    // R16: фактический пик буфера готовых-не-по-порядку чанков (байты PCM)
    // и сумма вставленных пауз — журнал/отчёт не должны показывать нули.
    let mut max_buffered_bytes = 0usize;
    let mut pause_samples = 0u64;
    let mut workers_local_busy: Vec<Option<(usize, u64)>> =
        workers.iter().map(|w| w.busy).collect();

    loop {
        let cancelled = d.cancel.load(Ordering::SeqCst);
        if cancelled && !*cancel_sent {
            *cancel_sent = true;
            for p in procs.iter().flatten() {
                let _ = p.send(&Cmd::Cancel);
            }
        }
        // выдача чанков: ≤ C в работе, окно планирования, только свободные
        // готовые воркеры живых процессов
        while file_err.is_none() && sink_err.is_none() && !cancelled && next_assign < total {
            let inflight = workers_local_busy.iter().filter(|b| b.is_some()).count();
            if inflight >= d.params.max_chunks || next_assign >= next_emit + window {
                break;
            }
            let free = workers
                .iter()
                .enumerate()
                .find(|(wi, w)| {
                    w.alive && w.ready && child_alive[w.ci] && workers_local_busy[*wi].is_none()
                })
                .map(|(wi, _)| wi);
            let Some(wi) = free else { break };
            let (w_ci, w_wid) = (workers[wi].ci, workers[wi].wid);
            let task = &tasks[next_assign as usize];
            let cmd = Cmd::AssignChunk {
                worker: w_wid,
                pos: job.pos,
                index: task.index,
                model_text: task.model_text.clone(),
                pause_s: task.pause_s,
                seed,
            };
            let send_res = procs
                .get(w_ci)
                .and_then(|p| p.as_ref())
                .map(|p| p.send(&cmd));
            match send_res {
                Some(Ok(())) => {
                    workers_local_busy[wi] = Some((job.pos, task.index));
                    workers[wi].busy = Some((job.pos, task.index));
                    assigned_at.insert(task.index, (Instant::now(), w_wid));
                    last_seen[w_ci] = Instant::now();
                    next_assign += 1;
                }
                _ => {
                    // процесс не отвечает — завершить СВОЙ PID, воркеры мертвы
                    (d.emit)(JobEvent::Log(format!(
                        "ВНИМАНИЕ: команда чанка процессу {w_ci} не доставлена — процесс \
                         завершается"
                    )));
                    if let Some(Some(p)) = procs.get_mut(w_ci) {
                        kill_and_reap(&mut p.child, d, w_ci);
                    }
                    child_alive[w_ci] = false;
                    mark_child_dead(w_ci, workers, child_alive);
                    for (i2, b) in workers_local_busy.iter_mut().enumerate() {
                        if workers[i2].ci == w_ci {
                            *b = None;
                        }
                    }
                    if file_err.is_none() {
                        file_err = Some(format!(
                            "разрыв IPC с процессом {w_ci} на чанке {next_assign}"
                        ));
                    }
                }
            }
        }

        let inflight = workers_local_busy.iter().filter(|b| b.is_some()).count();
        let file_done = next_emit == total;
        if (file_done && inflight == 0 && buffer.is_empty())
            || (file_err.is_some() && inflight == 0)
            || (sink_err.is_some() && inflight == 0)
            || (cancelled && inflight == 0)
        {
            break;
        }

        match rx.recv_timeout(POLL) {
            Ok((ci, ev)) => {
                last_seen[ci] = Instant::now();
                match ev {
                    ChildEvent::ChunkAudio {
                        worker,
                        pos,
                        index,
                        pause_s,
                        denoise: tag,
                        repeat_note,
                        pcm,
                    } => {
                        if pos != job.pos {
                            continue; // событие прошлого файла (гонка отмены) — игнорируем
                        }
                        if let Some(wi) = workers.iter().position(|w| w.ci == ci && w.wid == worker)
                        {
                            workers_local_busy[wi] = None;
                            workers[wi].busy = None;
                        }
                        if file_err.is_some() || sink_err.is_some() {
                            continue; // файл уже остановлен — результат не нужен
                        }
                        let (ms, row_worker) = assigned_at
                            .remove(&index)
                            .map(|(t0, wid)| (t0.elapsed().as_millis(), wid))
                            .unwrap_or((0, worker));
                        let pcm_len = pcm.len();
                        buffer.insert(
                            index,
                            Buffered {
                                pcm,
                                pause_s,
                                denoise: tag.clone(),
                            },
                        );
                        // пик буфера готовых-не-по-порядку (диагностика R16)
                        let buffered_bytes: usize = buffer.values().map(|b| b.pcm.len() * 4).sum();
                        max_buffered_bytes = max_buffered_bytes.max(buffered_bytes);
                        let text = file_plan
                            .texts
                            .get(index as usize)
                            .cloned()
                            .unwrap_or_default();
                        let idx = index as usize;
                        if let Some(slot) = log_rows.get_mut(idx) {
                            *slot = Some(app_core::pipeline::ChunkLogRow {
                                index: idx,
                                text,
                                worker_id: Some(row_worker),
                                ms: Some(ms),
                                denoise: denoise_from_tag(&tag),
                                speech_samples: pcm_len,
                                pause_s: tasks.get(idx).map(|t| t.pause_s).unwrap_or(pause_s),
                                repeat_note,
                            });
                        }
                        // упорядоченная выдача в sink (строго по индексам)
                        while let Some(b) = buffer.remove(&next_emit) {
                            match denoise_from_tag(&b.denoise) {
                                app_core::pool::DenoiseChunkStatus::Applied => denoise.applied += 1,
                                app_core::pool::DenoiseChunkStatus::Off => denoise.off += 1,
                                app_core::pool::DenoiseChunkStatus::Missing => denoise.missing += 1,
                                app_core::pool::DenoiseChunkStatus::Failed(e) => {
                                    denoise.failed += 1;
                                    if denoise.first_error.is_none() {
                                        denoise.first_error = Some(e);
                                    }
                                }
                            }
                            let pause = if next_emit + 1 == total {
                                None // последний чанк файла — без паузы
                            } else {
                                b.pause_s
                            };
                            if let Err(e) = sink.write_chunk(next_emit as usize, &b.pcm, pause) {
                                sink_err = Some(format!("ошибка записи аудио: {e:#}"));
                                break;
                            }
                            if let Some(p) = pause {
                                // та же конверсия паузы в сэмплы, что в sink
                                pause_samples += (p.max(0.0) * POCKET_RATE as f32) as u64;
                            }
                            done_count += 1;
                            (d.emit)(JobEvent::FileProgress {
                                index: k,
                                total: total_files,
                                done: done_count,
                                chunks_total: total as usize,
                            });
                            next_emit += 1;
                        }
                    }
                    ChildEvent::Msg(Ev::ChunkFailed {
                        worker,
                        pos,
                        index,
                        error,
                    }) => {
                        if pos != job.pos {
                            // R26: поздний отказ прошлого файла не должен
                            // сбрасывать busy текущего файла у того же воркера.
                            continue;
                        }
                        if let Some(wi) = workers.iter().position(|w| w.ci == ci && w.wid == worker)
                        {
                            workers_local_busy[wi] = None;
                            workers[wi].busy = None;
                        }
                        if error == "отменено" {
                            continue;
                        }
                        // Ошибка движка терминальна для воркера (hybrid.rs
                        // после неё выходит из цикла). Сразу снимаем ready/
                        // alive, иначе диспетчер успевает выдать ему чанк
                        // СЛЕДУЮЩЕГО файла, и поздний WorkerError ложно
                        // помечает этот файл Failed.
                        if let Some(wi) = workers.iter().position(|w| w.ci == ci && w.wid == worker)
                        {
                            workers[wi].alive = false;
                            workers[wi].ready = false;
                        }
                        if file_err.is_none() {
                            file_err = Some(format!("чанк {}: {error}", index + 1));
                        }
                    }
                    ChildEvent::Msg(Ev::WorkerError { worker, error }) => {
                        (d.emit)(JobEvent::Log(format!(
                            "ВНИМАНИЕ: процесс {ci}, воркер {worker}: {error}"
                        )));
                        let had_busy = workers.iter().any(|w| {
                            w.ci == ci && w.wid == worker && busy_matches_file(w.busy, job.pos)
                        });
                        for (wi, w) in workers.iter_mut().enumerate() {
                            if w.ci == ci && w.wid == worker {
                                w.alive = false;
                                w.ready = false;
                                w.busy = None;
                                workers_local_busy[wi] = None;
                            }
                        }
                        if had_busy && file_err.is_none() {
                            file_err =
                                Some(format!("воркер процесса {ci} погиб на чанке: {error}"));
                        }
                        if !workers.iter().any(|w| w.alive && w.ready) && file_err.is_none() {
                            file_err = Some("все воркеры дочерних процессов погибли".into());
                        }
                    }
                    ChildEvent::Msg(Ev::Ready { worker }) => {
                        if let Some(w) = workers
                            .iter_mut()
                            .find(|w| w.ci == ci && w.wid == worker && !w.ready)
                        {
                            w.ready = true;
                            *workers_ready += 1;
                        }
                    }
                    ChildEvent::Msg(Ev::PocketLoaded { .. }) => {
                        *pocket_loads += 1;
                    }
                    ChildEvent::Msg(Ev::Stopped { worker }) => {
                        // R21: Stopped — воркер завершился (в т.ч. после
                        // ошибки движка); процесс жив и обслуживает
                        // остальные воркеры. Ресурсы процесса не потеряны.
                        let mut had_busy = false;
                        if let Some(wi) = workers.iter().position(|w| w.ci == ci && w.wid == worker)
                        {
                            had_busy = busy_matches_file(workers_local_busy[wi], job.pos);
                            workers_local_busy[wi] = None;
                            workers[wi].alive = false;
                            workers[wi].ready = false;
                            workers[wi].busy = None;
                        }
                        if had_busy && file_err.is_none() {
                            file_err =
                                Some(format!("воркер процесса {ci} завершился до возврата чанка"));
                        }
                    }
                    ChildEvent::Msg(Ev::Exiting) => {
                        // Процесс завершается (все воркеры остановлены) —
                        // вот здесь мертвы все его воркеры.
                        mark_child_dead(ci, workers, child_alive);
                        for (wi, w) in workers.iter().enumerate() {
                            if w.ci == ci && busy_matches_file(workers_local_busy[wi], job.pos) {
                                workers_local_busy[wi] = None;
                                if file_err.is_none() {
                                    file_err =
                                        Some(format!("процесс {ci} завершился до возврата чанка"));
                                }
                            }
                        }
                    }
                    ChildEvent::Msg(_) => {}
                    ChildEvent::Closed(reason) => {
                        (d.emit)(JobEvent::Log(format!(
                            "ВНИМАНИЕ: дочерний процесс {ci} завершился: {reason}"
                        )));
                        mark_child_dead(ci, workers, child_alive);
                        for (wi, w) in workers.iter().enumerate() {
                            if w.ci == ci && workers_local_busy[wi].is_some() {
                                workers_local_busy[wi] = None;
                                if file_err.is_none() {
                                    file_err = Some(format!(
                                        "дочерний процесс {ci} погиб до возврата чанка: {reason}"
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                for ci in 0..child_alive.len() {
                    if child_alive[ci] {
                        mark_child_dead(ci, workers, child_alive);
                    }
                }
                if file_err.is_none() {
                    file_err = Some("IPC всех дочерних процессов закрыт".into());
                }
            }
        }

        // watchdog: молчащий процесс с чанком в работе
        for ci in 0..child_alive.len() {
            if child_alive[ci]
                && workers.iter().any(|w| w.ci == ci && w.busy.is_some())
                && last_seen[ci].elapsed() > d.watchdog
            {
                (d.emit)(JobEvent::Log(format!(
                    "ВНИМАНИЕ: watchdog: процесс {ci} молчит >{:?} — процесс завершается",
                    d.watchdog
                )));
                if let Some(Some(p)) = procs.get_mut(ci) {
                    kill_and_reap(&mut p.child, d, ci);
                }
                child_alive[ci] = false;
                mark_child_dead(ci, workers, child_alive);
                // R26: busy-слоты убитого процесса освобождаются и в
                // локальной карте — иначе inflight не дойдёт до нуля и файл
                // не завершится до внешней отмены.
                for (wi, w) in workers.iter().enumerate() {
                    if w.ci == ci {
                        workers_local_busy[wi] = None;
                    }
                }
                if file_err.is_none() {
                    file_err = Some(format!("процесс {ci} завис (watchdog)"));
                }
            }
        }
    }

    // --- финализация/публикация (тот же sink и та же семантика G5.1) ---
    let cfg = JobConfig {
        settings: d.params.settings.clone(),
        text: text.clone(),
        out_path: job.out.clone(),
    };
    // Строки журнала чанков собирает диспетчер: тексты из плана,
    // воркер/время — от выдачи команды до готовности чанка (включает IPC,
    // но доминирует синтез в дочернем процессе), денойз/заметка о
    // перегенерации — из кадра ChunkDone
    let log_rows: Vec<_> = log_rows.into_iter().flatten().collect();
    let speech_samples: u64 = log_rows.iter().map(|r| r.speech_samples as u64).sum();
    let outcome_like = |status: RunStatus, path: Option<std::path::PathBuf>| StreamOutcome {
        status,
        path,
        partial_path: partial_path.clone(),
        // R16: фактическая топология (P×W загруженных Pocket), не C
        workers: d.params.children.saturating_mul(d.params.workers_per_child),
        base_seed: seed,
        max_buffered: window as usize,
        max_buffered_bytes,
        chunks_done: done_count,
        total_chunks: total as usize,
        sample_rate: POCKET_RATE,
        speech_samples,
        pause_samples,
        denoise_report: denoise.clone(),
        chunks: log_rows.clone(),
        plan_notes: file_plan.notes.clone(),
    };
    let res = if let Some(err) = file_err.or(sink_err) {
        let se = app_core::pipeline::StreamError {
            message: err,
            partial: partial_path.clone(),
            chunks_done: done_count,
            total: total as usize,
            base_seed: seed,
            publish_failed: false,
        };
        crate::job::finish_from_error(&cfg, &anyhow::Error::new(se), 0.0)
    } else if next_emit == total && !d.cancel.load(Ordering::SeqCst) {
        // G5.1: ТОЧКА РЕШЕНИЯ. Проверка отмены выполняется здесь, перед
        // Finalizing: если «Стоп» нажат после выдачи последнего чанка, но до
        // финализации, публикации (и замены существующего файла) НЕ будет —
        // ровно как в одиночном пути (pipeline.rs понижает Completed до
        // Cancelled до фиксации). После входа в эту ветку отмена публикацию
        // уже не отзывает.
        (d.emit)(JobEvent::FilePhase {
            index: k,
            phase: crate::job::JobPhase::Finalizing,
        });
        match sink.finish() {
            Ok(fin) => {
                (d.emit)(JobEvent::FilePhase {
                    index: k,
                    phase: crate::job::JobPhase::Publishing,
                });
                match fin.publish() {
                    Ok(published) => crate::job::finish_from_outcome(
                        &cfg,
                        outcome_like(RunStatus::Completed, Some(published)),
                        0.0,
                        &d.cancel,
                        s.overwrite_existing,
                        existed_before,
                    ),
                    Err(e) => {
                        let se = app_core::pipeline::StreamError {
                            message: format!("ошибка публикации: {e:#}"),
                            partial: partial_path.clone(),
                            chunks_done: done_count,
                            total: total as usize,
                            base_seed: seed,
                            publish_failed: true,
                        };
                        crate::job::finish_from_error(&cfg, &anyhow::Error::new(se), 0.0)
                    }
                }
            }
            Err(e) => {
                let se = app_core::pipeline::StreamError {
                    message: format!("не удалось завершить кодирование: {e:#}"),
                    partial: partial_path.clone(),
                    chunks_done: done_count,
                    total: total as usize,
                    base_seed: seed,
                    publish_failed: false,
                };
                crate::job::finish_from_error(&cfg, &anyhow::Error::new(se), 0.0)
            }
        }
    } else {
        // отмена до точки решения — без публикации
        crate::job::finish_from_outcome(
            &cfg,
            outcome_like(RunStatus::Cancelled, None),
            0.0,
            &d.cancel,
            s.overwrite_existing,
            existed_before,
        )
    };
    crate::job::file_report_from_job_result(&job.input, &job.relative, &job.out, res)
}

// — Публичные реэкспорты/обёртки (модульная граница без цикличных зависимостей) —

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hybrid::{spawn_child_via_test_harness, ChildJobGuard};
    use crate::job::JobPhase;
    use crate::settings::GuiSettings;
    use std::sync::atomic::AtomicBool;

    fn sandbox(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let d =
            std::env::temp_dir().join(format!("g67_pipe_{}_{}_{}", std::process::id(), tag, nanos));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Сериализация E2E с реальными дочерними процессами (как hybrid::tests).
    static E2E_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    fn e2e_lock() -> std::sync::MutexGuard<'static, ()> {
        E2E_SERIAL.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// D-final: детерминированная проверка атрибуции позднего события
    /// предыдущего файла. WorkerError/Stopped не должны помечать Failed
    /// текущий файл; busy текущего файла — должны.
    #[test]
    fn late_worker_event_of_previous_file_is_ignored() {
        assert!(!busy_matches_file(Some((0, 7)), 1));
        assert!(!busy_matches_file(None, 1));
        assert!(busy_matches_file(Some((1, 7)), 1));
    }

    fn make_jobs(d: &Path, out_root: &Path, n: usize, chunks: usize) -> Vec<HybridJob> {
        let src = d.join("src");
        std::fs::create_dir_all(&src).unwrap();
        (0..n)
            .map(|i| {
                let input = src.join(format!("f{i}.txt"));
                // предложения длиннее лимита чанка (50 байт) — каждое
                // становится отдельным чанком
                let text: String = (0..chunks)
                    .map(|c| format!("Предложение номер {c} файла {i} с дополнительными словами. "))
                    .collect();
                std::fs::write(&input, text).unwrap();
                let out = out_root.join(format!("f{i}.wav"));
                HybridJob {
                    pos: i,
                    input,
                    relative: std::path::PathBuf::from(format!("f{i}.txt")),
                    out,
                    seed: 42 + i as u64,
                }
            })
            .collect()
    }

    fn fake_settings(out_root: &Path) -> GuiSettings {
        GuiSettings {
            out_dir: out_root.display().to_string(),
            chunk_log: true, // журнал чанков пишется и из чанк-конвейера
            ..Default::default()
        }
    }

    fn opts_for(settings: &GuiSettings) -> PipelineOptions {
        crate::job::pipeline_options(settings, std::path::PathBuf::from("fake-model"), None)
    }

    #[derive(Clone, PartialEq, Debug)]
    enum Mark {
        Started(usize),
        Done(usize),
        PhaseGen(usize),
        PhaseFin(usize),
        PhasePub(usize),
        Progress(usize, usize),
    }

    #[allow(clippy::too_many_arguments)]
    fn run_pipe(
        d: &Path,
        out_root: &Path,
        files: usize,
        chunks: usize,
        children: usize,
        wpc: usize,
        c: usize,
        cancel_after_first_done: bool,
    ) -> (ChunkPipeOutcome, Vec<Mark>) {
        let jobs = make_jobs(d, out_root, files, chunks);
        let settings = fake_settings(out_root);
        let params = ChunkPipeParams {
            settings: settings.clone(),
            opts: opts_for(&settings),
            jobs: jobs.clone(),
            total_files: files,
            workers_per_child: wpc,
            children,
            max_chunks: c,
            fake: true,
            test: Vec::new(),
        };
        let marks: Arc<std::sync::Mutex<Vec<Mark>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let cancel = Arc::new(AtomicBool::new(false));
        let emit: Arc<dyn Fn(JobEvent) + Send + Sync> = {
            let marks = Arc::clone(&marks);
            let cancel = Arc::clone(&cancel);
            Arc::new(move |ev: JobEvent| {
                let mut m = marks.lock().unwrap();
                match ev {
                    JobEvent::FileStarted { index, .. } => m.push(Mark::Started(index)),
                    JobEvent::FileDone { index, .. } => {
                        m.push(Mark::Done(index));
                        if cancel_after_first_done {
                            cancel.store(true, Ordering::SeqCst);
                        }
                    }
                    JobEvent::FilePhase { index, phase } => match phase {
                        JobPhase::Generating => m.push(Mark::PhaseGen(index)),
                        JobPhase::Finalizing => m.push(Mark::PhaseFin(index)),
                        JobPhase::Publishing => m.push(Mark::PhasePub(index)),
                    },
                    JobEvent::FileProgress { index, done, .. } => {
                        m.push(Mark::Progress(index, done))
                    }
                    _ => {}
                }
            })
        };
        let job_guard = ChildJobGuard::new();
        let spawn = |ci: usize| spawn_child_via_test_harness(&job_guard, ci);
        let driver = ChunkPipeDriver {
            params: &params,
            cancel: Arc::clone(&cancel),
            spawn: &spawn,
            emit: &emit,
            init_settled: &|_n| {},
            watchdog: Duration::from_secs(60),
            startup_timeout: Duration::from_secs(60),
            write_timeout: Duration::from_secs(10),
        };
        let outcome = run_chunk_pipeline(&driver).expect("чанк-конвейер");
        let out_marks = marks.lock().unwrap().clone();
        (outcome, out_marks)
    }

    /// E2E: 2×2, C=3, 4 файла по 3 чанка — все файлы готовы, следующий файл
    /// начинается только после терминального завершения предыдущего, фазы
    /// файла идут Generating→Finalizing→Publishing, PCM реально вернулся
    /// бинарными кадрами (WAV опубликован).
    #[test]
    fn chunkpipe_e2e_fake_sequential_files_ordered() {
        let _serial = e2e_lock();
        let d = sandbox("seq");
        let out_root = d.join("out");
        std::fs::create_dir_all(&out_root).unwrap();
        let (outcome, marks) = run_pipe(&d, &out_root, 4, 3, 2, 2, 3, false);
        assert_eq!(outcome.children_spawned, 2);
        assert!(
            outcome.workers_ready >= 2,
            "готовы воркеры: {}",
            outcome.workers_ready
        );
        for (i, r) in outcome.reports.iter().enumerate() {
            let r = r.as_ref().unwrap_or_else(|| panic!("файл {i} без отчёта"));
            assert_eq!(r.status, FileStatus::Completed, "файл {i}: {:?}", r.reason);
        }
        // строго последовательные файлы: Started(k+1) строго после Done(k)
        for k in 1..4usize {
            let started_k = marks
                .iter()
                .position(|m| *m == Mark::Started(k + 1))
                .unwrap_or_else(|| panic!("нет Started({})", k + 1));
            let done_k = marks
                .iter()
                .position(|m| *m == Mark::Done(k))
                .unwrap_or_else(|| panic!("нет Done({k})"));
            assert!(
                started_k > done_k,
                "файл {} начался ({started_k}) до терминального завершения {k} ({done_k})",
                k + 1
            );
        }
        // журнал чанков P>1: строки чанков собирает диспетчер (тексты из
        // плана, воркер/время/заметка о перегенерации — из кадра ChunkDone)
        for i in 0..4usize {
            let log = std::fs::read_to_string(out_root.join(format!("f{i}_log.txt")))
                .unwrap_or_else(|e| panic!("лог файла {i} не прочитан: {e}"));
            assert!(
                log.contains("[1] Предложение номер 0"),
                "нет строки первого чанка в логе файла {i}"
            );
            // число строк чанков и строк метрик совпадает с шапкой «чанков: N»
            let declared: usize = log
                .lines()
                .find_map(|l| {
                    l.strip_prefix("Формат: ").and_then(|r| {
                        r.split("чанков: ")
                            .nth(1)
                            .and_then(|n| n.trim().parse().ok())
                    })
                })
                .unwrap_or_else(|| panic!("нет шапки «чанков: N» в логе файла {i}"));
            let text_rows = log.lines().filter(|l| l.starts_with('[')).count();
            let metric_rows = log.lines().filter(|l| l.contains("-> воркер ")).count();
            assert_eq!(
                text_rows, declared,
                "файл {i}: строк чанков {text_rows}, заявлено {declared}"
            );
            assert_eq!(
                metric_rows, declared,
                "файл {i}: строк метрик {metric_rows}, заявлено {declared}"
            );
        }
        // фазы каждого файла: Gen < Fin < Pub <= Done
        for k in 1..=4usize {
            let pos = |want: &Mark| {
                marks
                    .iter()
                    .position(|m| m == want)
                    .unwrap_or_else(|| panic!("нет {:?} для {k}", want))
            };
            let g = pos(&Mark::PhaseGen(k));
            let f = pos(&Mark::PhaseFin(k));
            let pb = pos(&Mark::PhasePub(k));
            let dn = pos(&Mark::Done(k));
            assert!(g < f && f < pb && pb <= dn, "фазы {k}: {g}<{f}<{pb}<={dn}");
        }
        // прогресс чанков каждого файла дошёл до фактического числа чанков
        // (не менее 2 — параллелизм чанков реален)
        for k in 1..=4usize {
            let total_chunks = outcome.reports[k - 1].as_ref().unwrap().chunks_total;
            assert!(total_chunks >= 2, "файл {k}: чанков {total_chunks} < 2");
            assert!(
                marks.contains(&Mark::Progress(k, total_chunks)),
                "файл {k}: нет прогресса {total_chunks}/{}; marks={marks:?}",
                total_chunks
            );
        }
        // WAV реально опубликованы (PCM пришёл по IPC бинарным кадром)
        for i in 0..4 {
            let bytes = std::fs::read(out_root.join(format!("f{i}.wav"))).unwrap();
            assert!(bytes.starts_with(b"RIFF"), "f{i}.wav");
        }
    }

    /// E2E: C=1 при 2×2 — конвейер работает и с минимальным окном.
    #[test]
    fn chunkpipe_e2e_fake_c1_still_completes() {
        let _serial = e2e_lock();
        let d = sandbox("c1");
        let out_root = d.join("out");
        std::fs::create_dir_all(&out_root).unwrap();
        let (outcome, _) = run_pipe(&d, &out_root, 2, 3, 2, 2, 1, false);
        for (i, r) in outcome.reports.iter().enumerate() {
            let r = r.as_ref().unwrap();
            assert_eq!(r.status, FileStatus::Completed, "файл {i}: {:?}", r.reason);
        }
        assert!(out_root.join("f0.wav").is_file());
        assert!(out_root.join("f1.wav").is_file());
    }

    /// Полная проверка топологии на РЕАЛЬНЫХ дочерних процессах (fake-
    /// движок): все файлы Completed, спавн/готовность ровно P и P×W,
    /// строки журнала чанков = заявленному числу (нет потерь/дублей),
    /// фазы по порядку, WAV опубликованы, черновиков нет, все процессы
    /// дождались (reap). Одна функция — одинаковые проверки для 3/4/8/10/18
    /// (R16: тест 10/18 больше не мягче остальных).
    fn run_topology_checked(tag: &str, children: usize, wpc: usize, c: usize) {
        let _serial = e2e_lock();
        let d = sandbox(tag);
        let out_root = d.join("out");
        std::fs::create_dir_all(&out_root).unwrap();
        let (outcome, marks) = run_pipe(&d, &out_root, 3, 6, children, wpc, c, false);
        assert_eq!(
            outcome.children_spawned, children,
            "[{tag}] спавн процессов"
        );
        assert_eq!(
            outcome.children_reaped, outcome.children_spawned,
            "[{tag}] все процессы дождались (reap)"
        );
        assert!(
            outcome.workers_ready >= children * wpc,
            "[{tag}] готовы воркеры: {} (ожидалось ≥ {})",
            outcome.workers_ready,
            children * wpc
        );
        for (i, r) in outcome.reports.iter().enumerate() {
            let r = r
                .as_ref()
                .unwrap_or_else(|| panic!("[{tag}] файл {i} без отчёта"));
            assert_eq!(
                r.status,
                FileStatus::Completed,
                "[{tag}] файл {i}: {:?}",
                r.reason
            );
        }
        for i in 0..3usize {
            let log = std::fs::read_to_string(out_root.join(format!("f{i}_log.txt")))
                .unwrap_or_else(|e| panic!("[{tag}] лог файла {i}: {e}"));
            let declared: usize = log
                .lines()
                .find_map(|l| {
                    l.strip_prefix("Формат: ").and_then(|r| {
                        r.split("чанков: ")
                            .nth(1)
                            .and_then(|n| n.trim().parse().ok())
                    })
                })
                .unwrap_or_else(|| panic!("[{tag}] нет шапки чанков: {log}"));
            let text_rows = log.lines().filter(|l| l.starts_with('[')).count();
            assert_eq!(text_rows, declared, "[{tag}] файл {i}: потери/дубли чанков");
            let mut idx: Vec<&str> = log.lines().filter(|l| l.starts_with('[')).collect();
            idx.sort_unstable();
            idx.dedup();
            assert_eq!(idx.len(), declared, "[{tag}] файл {i}: дубли строк чанков");
        }
        for k in 1..=3usize {
            let pos = |want: &Mark| {
                marks
                    .iter()
                    .position(|m| m == want)
                    .unwrap_or_else(|| panic!("[{tag}] нет {:?} для {k}", want))
            };
            let (g, f, pb, dn) = (
                pos(&Mark::PhaseGen(k)),
                pos(&Mark::PhaseFin(k)),
                pos(&Mark::PhasePub(k)),
                pos(&Mark::Done(k)),
            );
            assert!(
                g < f && f < pb && pb <= dn,
                "[{tag}] фазы {k}: {g}<{f}<{pb}<={dn}"
            );
        }
        for i in 0..3usize {
            let bytes = std::fs::read(out_root.join(format!("f{i}.wav")))
                .unwrap_or_else(|e| panic!("[{tag}] f{i}.wav: {e}"));
            assert!(bytes.starts_with(b"RIFF"), "[{tag}] f{i}.wav");
        }
        let partials: Vec<_> = std::fs::read_dir(&out_root)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".partial."))
            .collect();
        assert!(partials.is_empty(), "[{tag}] черновики: {partials:?}");
    }

    /// G6.8 (ТЗ §11.5): расширенные топологии — РЕАЛЬНЫЕ дочерние процессы
    /// (тест-харнесс), fake-движок. Проверяется само масштабирование
    /// IPC/диспетчера (число процессов не ограничено настройками
    /// конкретного CPU).
    #[test]
    fn chunkpipe_e2e_fake_extended_topologies() {
        for (children, wpc, c) in [(3usize, 1usize, 3usize), (4, 1, 4), (4, 2, 8), (8, 1, 8)] {
            run_topology_checked(&format!("top{children}x{wpc}c{c}"), children, wpc, c);
        }
    }

    /// G6.8 (ТЗ §11.5 «при возможности»): 10 и 18 дочерних процессов —
    /// механика диспетчера/IPC не зависит от числа процессов (fake-движок,
    /// реальные дочерние процессы; аппаратные лимиты настроек на топологию
    /// теста не действуют — параметры передаются напрямую). R16: те же
    /// инструментированные проверки, что и для малых топологий.
    #[test]
    fn chunkpipe_e2e_fake_ten_and_eighteen_children() {
        for children in [10usize, 18usize] {
            run_topology_checked(&format!("many{children}"), children, 1, children);
        }
    }

    /// G6.8-FIX R24: гибель дочернего процесса СРЕДИ файла — БЕЗ внешнего
    /// `kill(pid)` по сохранённому PID (риск чужого PID после reuse/race).
    /// Процесс-жертва сам завершает себя SIGKILL после РЕАЛЬНО обработанного
    /// первого чанка (`TestFaults::suicide_after_first_chunk`), поэтому
    /// триггер по построению относится к выданному жертве чанку, а
    /// жизненный цикл синхронизирован владением `Child`.
    /// Проверяется: ровно один Failed с диагнозом гибели, выжившие доводят
    /// очередь, ВСЕ процессы дождались (reap) — осиротевших нет.
    #[test]
    fn chunkpipe_e2e_fake_child_death_partial_recovery() {
        let _serial = e2e_lock();
        let d = sandbox("death");
        let out_root = d.join("out");
        std::fs::create_dir_all(&out_root).unwrap();
        let jobs = make_jobs(&d, &out_root, 3, 40);
        let settings = fake_settings(&out_root);
        let mut faults = vec![crate::hybrid::TestFaults::default(); 3];
        faults[2].suicide_after_first_chunk = true;
        let params = ChunkPipeParams {
            settings: settings.clone(),
            opts: opts_for(&settings),
            jobs: jobs.clone(),
            total_files: 3,
            workers_per_child: 1,
            children: 3,
            max_chunks: 3,
            fake: true,
            test: faults,
        };
        let marks: Arc<std::sync::Mutex<Vec<Mark>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let cancel = Arc::new(AtomicBool::new(false));
        let marks2 = Arc::clone(&marks);
        let emit: Arc<dyn Fn(JobEvent) + Send + Sync> = Arc::new(move |ev: JobEvent| {
            let mut m = marks2.lock().unwrap();
            match ev {
                JobEvent::FileStarted { index, .. } => m.push(Mark::Started(index)),
                JobEvent::FileDone { index, .. } => m.push(Mark::Done(index)),
                JobEvent::FilePhase { index, phase } => match phase {
                    JobPhase::Generating => m.push(Mark::PhaseGen(index)),
                    JobPhase::Finalizing => m.push(Mark::PhaseFin(index)),
                    JobPhase::Publishing => m.push(Mark::PhasePub(index)),
                },
                JobEvent::FileProgress { index, done, .. } => m.push(Mark::Progress(index, done)),
                _ => {}
            }
        });
        let job_guard = ChildJobGuard::new();
        let spawn = |ci: usize| spawn_child_via_test_harness(&job_guard, ci);
        let driver = ChunkPipeDriver {
            params: &params,
            cancel: Arc::clone(&cancel),
            spawn: &spawn,
            emit: &emit,
            init_settled: &|_n| {},
            watchdog: Duration::from_secs(60),
            startup_timeout: Duration::from_secs(60),
            write_timeout: Duration::from_secs(10),
        };
        let outcome = run_chunk_pipeline(&driver).expect("конвейер жив после гибели процесса");
        assert_eq!(outcome.children_spawned, 3);
        // R27: не «PID не виден», а фактический wait/reap каждого СВОЕГО
        // процесса — включая самозавершившегося SIGKILL.
        assert_eq!(
            outcome.children_reaped, outcome.children_spawned,
            "все дочерние процессы дождались (reap), осиротевших нет"
        );
        let failed: Vec<_> = outcome
            .reports
            .iter()
            .filter_map(|r| r.as_ref())
            .filter(|r| r.status == FileStatus::Failed)
            .collect();
        assert_eq!(failed.len(), 1, "ровно один файл Failed");
        // формулировка зависит от того, какая ветка обнаружила гибель
        // (недоставка команды / Closed / Stopped до возврата чанка) —
        // все они обязаны явно указывать на гибель процесса/IPC
        let reason = failed[0].reason.as_deref().unwrap_or("");
        assert!(
            reason.contains("разрыв IPC")
                || reason.contains("завершился до возврата чанка")
                || reason.contains("погиб до возврата чанка")
                || reason.contains("погиб"),
            "диагноз гибели процесса: {:?}",
            failed[0].reason
        );
        // выжившие довели остальные файлы до конца
        let completed: Vec<_> = outcome
            .reports
            .iter()
            .filter_map(|r| r.as_ref())
            .filter(|r| r.status == FileStatus::Completed)
            .collect();
        assert_eq!(completed.len(), 2, "остальные файлы завершены выжившими");
        let partials: Vec<_> = std::fs::read_dir(&out_root)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".partial."))
            .collect();
        assert!(
            !partials.is_empty(),
            "у Failed-файла остался черновик для диагностики"
        );
    }

    /// G6.8-FIX R21: ошибка ОДНОГО воркера в P=2, W=2 (живой процесс с
    /// уцелевшим воркером). До фикса `Ev::Stopped` помечал мёртвым весь
    /// дочерний процесс: он не получал Shutdown и утекал с W−1 Pocket.
    /// Проверяется: отказ помечен как воркерный (не процессный), второй
    /// файл выполнен выжившими воркерами, все процессы дождались.
    #[test]
    fn chunkpipe_e2e_worker_error_keeps_process_alive() {
        let _serial = e2e_lock();
        let d = sandbox("worker_err");
        let out_root = d.join("out");
        std::fs::create_dir_all(&out_root).unwrap();
        let jobs = make_jobs(&d, &out_root, 2, 8);
        let settings = fake_settings(&out_root);
        let mut faults = vec![crate::hybrid::TestFaults::default(); 2];
        // воркер 0 процесса 0 падает на своём первом чанке
        faults[0].fail_first_chunk_workers = vec![0];
        let params = ChunkPipeParams {
            settings: settings.clone(),
            opts: opts_for(&settings),
            jobs: jobs.clone(),
            total_files: 2,
            workers_per_child: 2,
            children: 2,
            max_chunks: 4,
            fake: true,
            test: faults,
        };
        let logs: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let cancel = Arc::new(AtomicBool::new(false));
        let logs2 = Arc::clone(&logs);
        let emit: Arc<dyn Fn(JobEvent) + Send + Sync> = Arc::new(move |ev: JobEvent| {
            if let JobEvent::Log(line) = ev {
                logs2.lock().unwrap().push(line);
            }
        });
        let job_guard = ChildJobGuard::new();
        let spawn = |ci: usize| spawn_child_via_test_harness(&job_guard, ci);
        let driver = ChunkPipeDriver {
            params: &params,
            cancel: Arc::clone(&cancel),
            spawn: &spawn,
            emit: &emit,
            init_settled: &|_n| {},
            watchdog: Duration::from_secs(60),
            startup_timeout: Duration::from_secs(60),
            write_timeout: Duration::from_secs(10),
        };
        let outcome = run_chunk_pipeline(&driver).expect("конвейер завершился");
        let logs = logs.lock().unwrap().clone();
        // отказ воркера виден в журнале, гибели ПРОЦЕССА нет
        assert!(
            logs.iter().any(|l| l.contains("процесс 0, воркер 0")),
            "воркерный диагноз: {logs:?}"
        );
        assert!(
            !logs
                .iter()
                .any(|l| l.contains("дочерний процесс 0 завершился")),
            "живой процесс не помечен мёртвым: {logs:?}"
        );
        assert_eq!(
            outcome.children_reaped, outcome.children_spawned,
            "все процессы дождались (reap)"
        );
        assert_eq!(outcome.pocket_loads, 0, "fake: Pocket не загружаются");
        assert_eq!(
            outcome.workers_ready, 4,
            "все P×W воркеров готовы (процессы живы)"
        );
        let failed: Vec<_> = outcome
            .reports
            .iter()
            .filter_map(|r| r.as_ref())
            .filter(|r| r.status == FileStatus::Failed)
            .collect();
        let completed: Vec<_> = outcome
            .reports
            .iter()
            .filter_map(|r| r.as_ref())
            .filter(|r| r.status == FileStatus::Completed)
            .collect();
        assert_eq!(failed.len(), 1, "файл с упавшим воркером — Failed");
        assert_eq!(
            completed.len(),
            1,
            "второй файл выполнен выжившими воркерами (процесс жив)"
        );
        let reason = failed[0].reason.as_deref().unwrap_or("");
        assert!(
            reason.contains("тестовое внедрение: ошибка движка"),
            "диагноз ошибки воркера (не гибели процесса): {:?}",
            failed[0].reason
        );
        assert!(
            !reason.contains("завершился до возврата чанка")
                && !reason.contains("погиб до возврата чанка"),
            "процесс жив: {:?}",
            failed[0].reason
        );
    }

    /// G6.8-FIX R20: отмена ПОСЛЕ выдачи последнего чанка, но ДО Finalizing,
    /// не публикует файл; при overwrite_existing=true существующий файл
    /// остаётся побайтово неизменным (G5.1: решение — в единой точке).
    #[test]
    fn chunkpipe_cancel_after_last_chunk_does_not_publish() {
        let _serial = e2e_lock();
        let d = sandbox("cancel_publish");
        let out_root = d.join("out");
        std::fs::create_dir_all(&out_root).unwrap();
        let jobs = make_jobs(&d, &out_root, 1, 3);
        // существующий результат: отмена не имеет права его заменить
        let old = b"OLD-AUDIO-MUST-SURVIVE".to_vec();
        std::fs::write(&jobs[0].out, &old).unwrap();
        let mut settings = fake_settings(&out_root);
        settings.overwrite_existing = true;
        let params = ChunkPipeParams {
            settings: settings.clone(),
            opts: opts_for(&settings),
            jobs: jobs.clone(),
            total_files: 1,
            workers_per_child: 2,
            children: 1,
            max_chunks: 2,
            fake: true,
            test: Vec::new(),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        // отмена ровно в окне после последнего FileProgress и до Finalizing
        let cancel2 = Arc::clone(&cancel);
        let emit: Arc<dyn Fn(JobEvent) + Send + Sync> = Arc::new(move |ev: JobEvent| {
            if let JobEvent::FileProgress {
                done, chunks_total, ..
            } = ev
            {
                if done == chunks_total {
                    cancel2.store(true, Ordering::SeqCst);
                }
            }
        });
        let job_guard = ChildJobGuard::new();
        let spawn = |ci: usize| spawn_child_via_test_harness(&job_guard, ci);
        let driver = ChunkPipeDriver {
            params: &params,
            cancel: Arc::clone(&cancel),
            spawn: &spawn,
            emit: &emit,
            init_settled: &|_n| {},
            watchdog: Duration::from_secs(60),
            startup_timeout: Duration::from_secs(60),
            write_timeout: Duration::from_secs(10),
        };
        let outcome = run_chunk_pipeline(&driver).expect("конвейер завершился");
        let rep = outcome.reports[0].as_ref().expect("отчёт файла");
        assert_eq!(
            rep.status,
            FileStatus::Cancelled,
            "отмена до точки решения: {:?}",
            rep.reason
        );
        assert_eq!(
            std::fs::read(&jobs[0].out).unwrap(),
            old,
            "существующий файл не заменён (G5.1)"
        );
        assert_eq!(outcome.children_reaped, outcome.children_spawned);
    }

    /// B-final: ожидание выхода ограничено polling-ом try_wait — не
    /// блокирующим Child::wait(); после kill процесс подтверждается.
    #[test]
    #[cfg(unix)]
    fn poll_exit_is_bounded_and_reaps() {
        // живой процесс: без kill за 60 мс выхода нет — функция возвращает
        // None, не блокируясь
        let mut alive = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep");
        let t0 = Instant::now();
        assert!(
            poll_exit(&mut alive, Duration::from_millis(60)).is_none(),
            "без завершения — None"
        );
        assert!(t0.elapsed() < Duration::from_secs(2), "без блокировки");
        // kill + ограниченный polling подтверждает выход (SIGKILL)
        let _ = alive.kill();
        assert!(
            poll_exit(&mut alive, Duration::from_secs(5)).is_some(),
            "после kill выход подтверждён"
        );
        // уже вышедший процесс (код 7) подтверждается без kill
        let mut exited = std::process::Command::new("sh")
            .args(["-c", "exit 7"])
            .spawn()
            .expect("sh");
        let st = poll_exit(&mut exited, Duration::from_secs(5)).expect("выход");
        assert_eq!(st.code(), Some(7));
    }

    /// G6.8-FIX R23: отмена ДО старта не спавнит процессы и не грузит
    /// P×W Pocket. Спавнер намеренно паникует — вызов должен быть
    /// недостижим.
    #[test]
    fn chunkpipe_cancel_before_start_spawns_nothing() {
        let _serial = e2e_lock();
        let d = sandbox("cancel_start");
        let out_root = d.join("out");
        std::fs::create_dir_all(&out_root).unwrap();
        let jobs = make_jobs(&d, &out_root, 2, 3);
        let settings = fake_settings(&out_root);
        let params = ChunkPipeParams {
            settings: settings.clone(),
            opts: opts_for(&settings),
            jobs,
            total_files: 2,
            workers_per_child: 2,
            children: 2,
            max_chunks: 4,
            fake: true,
            test: Vec::new(),
        };
        let cancel = Arc::new(AtomicBool::new(true)); // отменено ДО старта
        let emit: Arc<dyn Fn(JobEvent) + Send + Sync> = Arc::new(|_| {});
        let spawn = |_ci: usize| -> Result<SpawnedChild> {
            panic!("спавн после отмены недостижим (R23)")
        };
        let driver = ChunkPipeDriver {
            params: &params,
            cancel,
            spawn: &spawn,
            emit: &emit,
            init_settled: &|_n| {},
            watchdog: Duration::from_secs(60),
            startup_timeout: Duration::from_secs(60),
            write_timeout: Duration::from_secs(10),
        };
        let outcome = run_chunk_pipeline(&driver).expect("отмена — не ошибка");
        assert_eq!(outcome.children_spawned, 0, "процессы не запускались");
        assert_eq!(outcome.pocket_loads, 0, "модели не загружались");
        assert_eq!(outcome.children_reaped, 0);
        for rep in &outcome.reports {
            let rep = rep.as_ref().expect("отчёт");
            assert_eq!(rep.status, FileStatus::Skipped, "{:?}", rep.reason);
        }
    }

    /// E2E отмена после первого готового файла: новый файл не начинается,
    /// оставшиеся — Skipped, опубликованное цело.
    #[test]
    fn chunkpipe_e2e_fake_cancel_between_files() {
        let _serial = e2e_lock();
        let d = sandbox("cancel");
        let out_root = d.join("out");
        std::fs::create_dir_all(&out_root).unwrap();
        let (outcome, marks) = run_pipe(&d, &out_root, 3, 2, 1, 2, 2, true);
        let completed = outcome
            .reports
            .iter()
            .filter(|r| {
                r.as_ref()
                    .map(|r| r.status == FileStatus::Completed)
                    .unwrap_or(false)
            })
            .count();
        assert_eq!(completed, 1, "готов ровно первый файл");
        let done1 = marks.iter().position(|m| *m == Mark::Done(1)).unwrap();
        assert!(
            marks
                .iter()
                .enumerate()
                .all(|(i, m)| i < done1 || !matches!(m, Mark::Started(3))),
            "файл 3 не стартует после отмены"
        );
        assert!(out_root.join("f0.wav").is_file());
        let skipped = outcome
            .reports
            .iter()
            .filter(|r| {
                r.as_ref()
                    .map(|r| r.status == FileStatus::Skipped)
                    .unwrap_or(false)
            })
            .count();
        assert!(skipped >= 1, "незапущенные файлы помечены Skipped");
    }
}
