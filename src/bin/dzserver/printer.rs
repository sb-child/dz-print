// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at http://mozilla.org/MPL/2.0/.

//! 打印队列的唯一消费者：连接、等就绪、逐页打印、错误后作废当前 job 并重连。

use crate::{
    common::{
        PrintArgs, PrintSettings, SHUTDOWN_TIMEOUT,
        printer::{PagePrintError, print_pages, query_info, query_status},
    },
    job::{FailureReason, FailureStage, JobFailure, JobId, JobState, JobStore},
    render::RenderedJob,
};
use dz_print::{
    command::status::PrinterStatus,
    frontend::{Device, DeviceConfig, FrontendError, StallOutcome},
};
use mytm::TaskManager;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const RECONNECT_DELAY: Duration = Duration::from_secs(1);
const STATUS_POLL: Duration = Duration::from_millis(500);
/// 空闲时一次主动重连的窗口。
///
/// 窗口内没连上就回到主循环，先看有没有已经渲染好的 job，避免队列里的任务
/// 被一个长期离线的打印机拖住。取值覆盖一次 `CONNECT_TIMEOUT`，否则打印机
/// 打开稍慢时会在每次尝试中途被截断，永远连不上。
const IDLE_RECONNECT_WINDOW: Duration = CONNECT_TIMEOUT;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrinterProfile {
    pub head_dots: u16,
    /// 设备上报的 DPI；Typst 任务需要它来换算打印头物理宽度。
    pub dpi: Option<u16>,
}

pub struct PrinterWorker {
    tm: TaskManager,
    config: DeviceConfig,
    store: JobStore,
    rx: mpsc::Receiver<RenderedJob>,
    /// 当前连接到的打印机的打印头点数。
    ///
    /// 首次成功连接之前是 `None`，设备断开时也清回 `None`；打印 worker 在
    /// 空闲时会主动重连（见 [`Self::run`]），所以渲染 worker 不会一直等下去。
    profile_tx: watch::Sender<Option<PrinterProfile>>,
    device: Option<Device>,
    sent_settings: Option<PrintSettings>,
}

impl PrinterWorker {
    pub fn new(
        tm: TaskManager,
        args: PrintArgs,
        store: JobStore,
        rx: mpsc::Receiver<RenderedJob>,
        profile_tx: watch::Sender<Option<PrinterProfile>>,
    ) -> Self {
        let config = args.device_config();
        Self {
            tm,
            config,
            store,
            rx,
            profile_tx,
            device: None,
            sent_settings: None,
        }
    }

    pub async fn run(
        mut self,
        task_token: CancellationToken,
        shutdown: CancellationToken,
    ) -> anyhow::Result<()> {
        // 渲染 worker 要等打印头点数才能开始，所以先连一次并发布 profile；
        // 打印机不在线时这里会一直重试，job 留在入口队列里。
        if !self.ensure_device(&shutdown, &shutdown, None).await {
            self.drop_device().await;
            return Ok(());
        }

        loop {
            // 设备掉了又没有 job 时，打印 worker 必须自己重连：渲染 worker
            // 在 profile 为 `None` 时不会产出任何 job，如果这里只等渲染结果，
            // 两边会一直互相等待，打印机恢复后也只能靠重启进程。
            if self.device.is_none() {
                match self.rx.try_recv() {
                    Ok(job) => {
                        self.handle_job(job, &shutdown).await;
                        continue;
                    }
                    Err(mpsc::error::TryRecvError::Empty) => {}
                    Err(mpsc::error::TryRecvError::Disconnected) => break,
                }

                let deadline = Instant::now() + IDLE_RECONNECT_WINDOW;
                if self
                    .ensure_device(&task_token, &shutdown, Some(deadline))
                    .await
                {
                    info!("printer reconnected while idle");
                } else if task_token.is_cancelled() || shutdown.is_cancelled() {
                    break;
                }
                continue;
            }

            let job = tokio::select! {
                _ = task_token.cancelled() => break,
                _ = shutdown.cancelled() => break,
                job = self.rx.recv() => match job {
                    Some(job) => job,
                    None => break,
                },
            };
            self.handle_job(job, &shutdown).await;
        }

        self.drop_device().await;
        Ok(())
    }

    async fn handle_job(&mut self, job: RenderedJob, token: &CancellationToken) {
        let id = job.id;

        if job.cancel.is_cancelled() || token.is_cancelled() {
            self.store.finish_cancelled(id);
            return;
        }

        self.store.set_state(id, JobState::WaitingForPrinter);
        match self.wait_ready(id, &job.cancel, token).await {
            ReadyState::Ready => {}
            ReadyState::Cancelled => {
                self.store.finish_cancelled(id);
                return;
            }
            ReadyState::TimedOut => {
                // 打印机长时间回不到可打印状态时，不要让后面的 job 一直
                // 排在它后面。作废当前 job，丢掉设备，下一个 job 重新连接。
                warn!(
                    job = %job_label(id),
                    timeout = ?self.config.print_done_timeout,
                    "printer did not become ready; failing this job"
                );
                let failure =
                    not_ready_failure(self.device.is_some(), self.config.print_done_timeout);
                self.store
                    .finish_failed(id, failure, Some(PrinterStatus::EnvNotReady));
                self.drop_device().await;
                return;
            }
        }

        // 排队期间设备可能被换掉；位图是按渲染时的打印头点数生成的，Typst
        // 文档还会用 DPI 换算物理宽度。参数不一致时不能直接打印，否则会按
        // 错误尺寸出纸。作废当前 job，设备保持连接，后面的 job 会用新发布的
        // profile 重新渲染。
        let Some(profile) = *self.profile_tx.borrow() else {
            error!(job = %job_label(id), "printer profile is missing after a successful connect");
            self.store.finish_failed(
                id,
                JobFailure::new(
                    FailureStage::Print,
                    FailureReason::Internal,
                    "打印头点数未知，无法确认渲染宽度",
                ),
                None,
            );
            return;
        };
        if let Some(failure) = profile_mismatch(job.head_dots, job.typst_profile, profile) {
            warn!(
                job = %job_label(id),
                rendered_head_dots = job.head_dots,
                ?job.typst_profile,
                connected = ?profile,
                "printer profile changed while the job was queued; failing this job"
            );
            self.store.finish_failed(id, failure, None);
            return;
        }

        self.store.set_state(id, JobState::Printing);
        info!(
            job = %job_label(id),
            pages = job.pages.len(),
            repeats = job.repeats,
            "print started"
        );

        match self.print_pages(&job).await {
            Ok(()) => {
                self.store
                    .finish_succeeded(id, Some(PrinterStatus::Printable));
                info!(job = %job_label(id), "print completed");
            }
            Err(PrintFailure::Cancelled) => {
                self.store.finish_cancelled(id);
                warn!(job = %job_label(id), "print cancelled");
                self.drop_device().await;
            }
            Err(PrintFailure::Device(error)) => {
                let (failure, status) = classify_error(&error);
                error!(job = %job_label(id), %error, "print failed");
                self.store.finish_failed(id, failure, status);
                self.drop_device().await;
            }
        }
    }

    /// 等打印机回到可打印状态。
    ///
    /// 最多等 [`DeviceConfig::print_done_timeout`](dz_print::frontend::DeviceConfig::print_done_timeout)；
    /// 超时后当前 job 失败，避免打印机一直不可用时把打印队列堵死。
    async fn wait_ready(
        &mut self,
        job_id: JobId,
        job_cancel: &CancellationToken,
        token: &CancellationToken,
    ) -> ReadyState {
        let deadline = Instant::now() + self.config.print_done_timeout;
        let mut logged_error: Option<PrinterStatus> = None;

        loop {
            if job_cancel.is_cancelled() || token.is_cancelled() {
                return ReadyState::Cancelled;
            }
            if Instant::now() >= deadline {
                return ReadyState::TimedOut;
            }
            // 设备不在（或刚被上一次查询失败丢掉）就重连；重连也受同一个
            // deadline 约束，不会在打印机长期离线时无限等。
            if !self.ensure_device(job_cancel, token, Some(deadline)).await {
                if job_cancel.is_cancelled() || token.is_cancelled() {
                    return ReadyState::Cancelled;
                }
                if Instant::now() >= deadline {
                    return ReadyState::TimedOut;
                }
                // `ensure_device` 只有取消或预算用完才返回 false；取消已经在上
                // 面处理，走到这里只可能是 deadline 被夹到 0 的边界情况。
                return ReadyState::TimedOut;
            }

            // `ensure_device` 返回 true 时一定已经设置 `device`；这里仍然按
            // 可选处理，避免以后调整状态机时直接 panic。
            let Some(dev) = self.device.as_ref() else {
                error!("printer disappeared after a successful connect");
                return ReadyState::TimedOut;
            };
            let status = query_status(dev, self.config.recv_timeout).await;

            // 等待期间的状态也要让客户端看得到：等 600s 的任务应该能说明
            // 自己是因为开盖还是缺纸在等。
            if let Ok(status) = status {
                self.store.set_printer_status(job_id, status);
            }

            match status {
                Ok(status) if matches!(status, PrinterStatus::Printable | PrinterStatus::NoJob) => {
                    if logged_error.take().is_some() {
                        info!(?status, "printer ready");
                    }
                    return ReadyState::Ready;
                }
                Ok(status) if status.is_error() => {
                    if logged_error != Some(status) {
                        warn!(?status, "printer not ready");
                        logged_error = Some(status);
                    }
                }
                Ok(status) => debug!(?status, "printer busy"),
                Err(error) => {
                    warn!(%error, "status query failed, reconnecting");
                    self.drop_device().await;
                }
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            tokio::select! {
                _ = job_cancel.cancelled() => return ReadyState::Cancelled,
                _ = token.cancelled() => return ReadyState::Cancelled,
                _ = tokio::time::sleep(STATUS_POLL.min(remaining)) => {}
            }
        }
    }

    /// 没有设备就连接并查询打印头点数；失败会退避重试。
    ///
    /// `deadline` 为 `Some` 时，超时后停止重试并返回 `false`。
    async fn ensure_device(
        &mut self,
        job_cancel: &CancellationToken,
        token: &CancellationToken,
        deadline: Option<Instant>,
    ) -> bool {
        if self.device.is_some() {
            return true;
        }

        loop {
            if job_cancel.is_cancelled() || token.is_cancelled() {
                return false;
            }
            // `deadline = None` 表示调用方希望一直重试（启动时的第一次连接）；
            // 每次尝试仍只给 `CONNECT_TIMEOUT`，避免一次 open 卡死整轮。
            let remaining = deadline
                .map(|deadline| deadline.saturating_duration_since(Instant::now()))
                .unwrap_or(CONNECT_TIMEOUT);
            if remaining.is_zero() {
                return false;
            }
            let connect_timeout = CONNECT_TIMEOUT.min(remaining);

            let dev = Device::new(&self.tm, self.config.clone());
            let ready = tokio::select! {
                _ = job_cancel.cancelled() => {
                    let _ = dev.shutdown(SHUTDOWN_TIMEOUT).await;
                    return false;
                }
                _ = token.cancelled() => {
                    let _ = dev.shutdown(SHUTDOWN_TIMEOUT).await;
                    return false;
                }
                result = tokio::time::timeout(connect_timeout, dev.ready()) => result,
            };

            match ready {
                Ok(Ok(())) => match query_info(&dev, self.config.recv_timeout).await {
                    Ok(printer_info) => {
                        printer_info.log_connected();
                        let profile = PrinterProfile {
                            head_dots: printer_info.head_dots,
                            dpi: printer_info.dpi,
                        };
                        let _ = self.profile_tx.send(Some(profile));
                        self.device = Some(dev);
                        self.sent_settings = None;
                        return true;
                    }
                    Err(error) => {
                        warn!(%error, "query printer info failed");
                        let _ = dev.shutdown(SHUTDOWN_TIMEOUT).await;
                    }
                },
                Ok(Err(error)) => {
                    warn!(%error, "printer open failed");
                    let _ = dev.shutdown(SHUTDOWN_TIMEOUT).await;
                }
                Err(_) => {
                    warn!(timeout = ?connect_timeout, "printer open timed out");
                    let _ = dev.shutdown(SHUTDOWN_TIMEOUT).await;
                }
            }

            // 退避不能超过剩余预算，否则最后会多睡一段再报告超时。
            let delay = deadline
                .map(|deadline| {
                    RECONNECT_DELAY.min(deadline.saturating_duration_since(Instant::now()))
                })
                .unwrap_or(RECONNECT_DELAY);
            if delay.is_zero() {
                return false;
            }
            tokio::select! {
                _ = job_cancel.cancelled() => return false,
                _ = token.cancelled() => return false,
                _ = tokio::time::sleep(delay) => {}
            }
        }
    }

    async fn print_pages(&mut self, job: &RenderedJob) -> Result<(), PrintFailure> {
        // 进入打印前 `wait_ready` 已经确认过连接，正常不会走到 else。
        let Some(dev) = self.device.as_ref() else {
            return Err(PrintFailure::Device(anyhow::anyhow!(
                "printer is not connected"
            )));
        };
        let label = job_label(job.id).to_string();
        let mut sent_settings = self.sent_settings.take();

        let result = print_pages(
            dev,
            &label,
            &job.pages,
            job.repeats,
            &mut sent_settings,
            &job.cancel,
        )
        .await;

        self.sent_settings = sent_settings;
        match result {
            Ok(()) => Ok(()),
            Err(PagePrintError::Cancelled) => Err(PrintFailure::Cancelled),
            Err(PagePrintError::Device(error)) => {
                Err(PrintFailure::Device(anyhow::Error::new(error)))
            }
        }
    }

    async fn drop_device(&mut self) {
        if let Some(dev) = self.device.take()
            && let Err(error) = dev.shutdown(SHUTDOWN_TIMEOUT).await
        {
            warn!(%error, "device shutdown failed");
        }
        self.sent_settings = None;
        // profile 表示“当前连接到的打印机”，断开后必须清空，否则换了一台
        // 打印头点数不同的打印机时，渲染会用旧设备的宽度。清空之后由
        // `run` 的空闲重连重新发布，不需要等下一个 job 触发。
        let _ = self.profile_tx.send(None);
    }
}

enum PrintFailure {
    Cancelled,
    Device(anyhow::Error),
}

/// `wait_ready` 的结果。
enum ReadyState {
    Ready,
    Cancelled,
    TimedOut,
}

/// 一直等不到可打印状态时生成的失败。
///
/// 设备根本没连上（`found = false`）和连上了但环境不正常，对客户端来说是
/// 两件事：前者要检查线 / 电源，后者要检查盖子 / 纸张。
fn not_ready_failure(found: bool, timeout: Duration) -> JobFailure {
    let (stage, reason, what) = if found {
        (
            FailureStage::WaitForPrinter,
            FailureReason::DeviceNotReady,
            "设备一直回不到可打印状态",
        )
    } else {
        (
            FailureStage::Connect,
            FailureReason::DeviceNotFound,
            "一直没有找到可用的设备",
        )
    };
    JobFailure::new(stage, reason, format!("{what}（等待 {timeout:?}）"))
}

/// 排队期间换了打印头宽度不同的设备时生成的失败。
///
/// 不重新渲染就继续打印会按错误宽度出纸，所以宁可作废这一份任务。
fn head_dots_changed(rendered: u16, connected: u16) -> JobFailure {
    JobFailure::new(
        FailureStage::Print,
        FailureReason::Internal,
        format!(
            "打印头点数在排队期间发生变化（渲染时 {rendered}，打印时 {connected}），请重新提交"
        ),
    )
}

/// 渲染结果和当前打印机是否兼容。
///
/// image 任务只依赖点数；Typst 任务还依赖 DPI（文档里的 `head_width`）。
fn profile_mismatch(
    job_head_dots: u16,
    job_typst_profile: Option<PrinterProfile>,
    profile: PrinterProfile,
) -> Option<JobFailure> {
    if profile.head_dots != job_head_dots {
        return Some(head_dots_changed(job_head_dots, profile.head_dots));
    }
    let rendered = job_typst_profile?;
    (rendered != profile).then(|| profile_changed(rendered, profile))
}

/// 排队期间 DPI 变化时生成的失败；点数变化由 [`head_dots_changed`] 处理。
///
/// Typst 文档的物理尺寸依赖 DPI，换设备后旧位图不能直接打。
fn profile_changed(rendered: PrinterProfile, connected: PrinterProfile) -> JobFailure {
    let dpi = |profile: PrinterProfile| {
        profile
            .dpi
            .map_or_else(|| "未知".to_owned(), |dpi| dpi.to_string())
    };
    JobFailure::new(
        FailureStage::Print,
        FailureReason::Internal,
        format!(
            "打印头参数在排队期间发生变化（渲染时 {} 点 / DPI {}，打印时 {} 点 / DPI {}），请重新提交",
            rendered.head_dots,
            dpi(rendered),
            connected.head_dots,
            dpi(connected),
        ),
    )
}

/// 把打印错误翻译成对外的失败描述，以及当时读到的设备状态。
///
/// `reason` 从「卡住的原因」取，`printer_status` 从「重置之后读回的结果」取：
/// 这两件事经常不一样（例如设备沉默、但 reset 之后能读到 `CoverOpened`）。
fn classify_error(error: &anyhow::Error) -> (JobFailure, Option<PrinterStatus>) {
    let message = format!("{error:#}");
    let failure = |stage, reason| JobFailure::new(stage, reason, message.clone());

    match error.downcast_ref::<FrontendError>() {
        Some(FrontendError::PrinterStatus { status }) => (
            failure(FailureStage::Print, FailureReason::PrinterStatus),
            Some(*status),
        ),
        Some(FrontendError::Stalled { cause, outcome }) => {
            let reason = match cause.as_ref() {
                FrontendError::PrinterSilent { .. } => FailureReason::PrinterSilent,
                FrontendError::PrintTimeout { .. } => FailureReason::PrintTimeout,
                FrontendError::PrintDidNotStart { .. } => FailureReason::PrintDidNotStart,
                FrontendError::WorkerGone | FrontendError::WorkerTimeout { .. } => {
                    FailureReason::Io
                }
                _ => FailureReason::Internal,
            };
            let status = match outcome {
                StallOutcome::Status(status) => Some(*status),
                StallOutcome::Silent => None,
            };
            (failure(FailureStage::Print, reason), status)
        }
        Some(FrontendError::PrintDidNotStart { .. }) => (
            failure(FailureStage::Print, FailureReason::PrintDidNotStart),
            None,
        ),
        Some(FrontendError::PrinterSilent { .. }) => (
            failure(FailureStage::Print, FailureReason::PrinterSilent),
            None,
        ),
        Some(FrontendError::PrintTimeout { .. }) => (
            failure(FailureStage::Print, FailureReason::PrintTimeout),
            None,
        ),
        Some(
            FrontendError::Write { .. }
            | FrontendError::Recv { .. }
            | FrontendError::WorkerGone
            | FrontendError::WorkerTimeout { .. }
            | FrontendError::ShutdownTimeout { .. },
        ) => (failure(FailureStage::Print, FailureReason::Io), None),
        _ => (failure(FailureStage::Print, FailureReason::Internal), None),
    }
}

fn job_label(id: JobId) -> Uuid {
    Uuid::from_bytes(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn stalled(cause: FrontendError, outcome: StallOutcome) -> anyhow::Error {
        anyhow::Error::new(FrontendError::Stalled {
            cause: Box::new(cause),
            outcome,
        })
    }

    fn silent_cause() -> FrontendError {
        FrontendError::PrinterSilent {
            polls: 2,
            timeout: Duration::from_millis(500),
        }
    }

    #[test]
    fn print_did_not_start_has_its_own_reason() {
        let (failure, status) =
            classify_error(&anyhow::Error::new(FrontendError::PrintDidNotStart {
                timeout: Duration::from_secs(3),
            }));
        assert_eq!(failure.reason, FailureReason::PrintDidNotStart);
        assert_eq!(failure.stage, FailureStage::Print);
        assert!(status.is_none());
    }

    #[test]
    fn stalled_keeps_a_concrete_printer_status() {
        let (failure, status) = classify_error(&stalled(
            silent_cause(),
            StallOutcome::Status(PrinterStatus::CoverOpened),
        ));
        assert_eq!(failure.reason, FailureReason::PrinterSilent);
        assert_eq!(status, Some(PrinterStatus::CoverOpened));
    }

    #[test]
    fn stalled_and_recovered_still_reports_the_silent_cause() {
        // 盖子松了一下又合上：打印机已经能应答，但这一页已经作废。
        let (failure, status) = classify_error(&stalled(
            silent_cause(),
            StallOutcome::Status(PrinterStatus::Printable),
        ));
        assert_eq!(failure.reason, FailureReason::PrinterSilent);
        assert_eq!(status, Some(PrinterStatus::Printable));
    }

    #[test]
    fn stalled_and_still_silent_has_no_status() {
        let (failure, status) = classify_error(&stalled(silent_cause(), StallOutcome::Silent));
        assert_eq!(failure.reason, FailureReason::PrinterSilent);
        assert!(status.is_none());
    }

    #[test]
    fn a_timeout_cause_is_not_reported_as_silence() {
        let (failure, _) = classify_error(&stalled(
            FrontendError::PrintTimeout {
                timeout: Duration::from_secs(600),
            },
            StallOutcome::Silent,
        ));
        assert_eq!(failure.reason, FailureReason::PrintTimeout);
    }

    #[test]
    fn usb_errors_are_io() {
        let (failure, _) = classify_error(&anyhow::Error::new(FrontendError::WorkerGone));
        assert_eq!(failure.reason, FailureReason::Io);
    }

    #[test]
    fn a_missing_device_is_a_connect_failure() {
        let failure = not_ready_failure(false, Duration::from_secs(600));
        assert_eq!(failure.stage, FailureStage::Connect);
        assert_eq!(failure.reason, FailureReason::DeviceNotFound);

        let failure = not_ready_failure(true, Duration::from_secs(600));
        assert_eq!(failure.stage, FailureStage::WaitForPrinter);
        assert_eq!(failure.reason, FailureReason::DeviceNotReady);
    }

    #[tokio::test]
    async fn dropping_the_device_clears_the_profile() {
        let cli = crate::Cli::try_parse_from(["dzserver", "/tmp", "127.0.0.1:0"]).unwrap();
        let tm = TaskManager::new();
        let (_job_tx, job_rx) = mpsc::channel(1);
        let (profile_tx, profile_rx) = watch::channel(None);
        let mut worker =
            PrinterWorker::new(tm.clone(), cli.print, JobStore::new(), job_rx, profile_tx);
        worker
            .profile_tx
            .send(Some(PrinterProfile {
                head_dots: 576,
                dpi: Some(300),
            }))
            .unwrap();

        // 断开后 profile 必须回到 None：下次连上的可能是别的打印机。
        // 打印 worker 会在空闲时主动重连并重新发布，不能靠等 job 触发。
        worker.drop_device().await;

        assert_eq!(*profile_rx.borrow(), None);
        tm.close();
    }

    #[test]
    fn a_changed_head_size_is_a_failure_with_both_sizes() {
        let failure = head_dots_changed(576, 384);
        assert_eq!(failure.stage, FailureStage::Print);
        assert_eq!(failure.reason, FailureReason::Internal);
        assert!(failure.message.contains("576"));
        assert!(failure.message.contains("384"));
    }

    #[test]
    fn profile_mismatch_only_rejects_dpi_for_typst() {
        let rendered = PrinterProfile {
            head_dots: 576,
            dpi: Some(300),
        };
        let same_dots = |dpi| PrinterProfile {
            head_dots: 576,
            dpi,
        };

        // 相同快照放行。
        assert!(profile_mismatch(576, Some(rendered), rendered).is_none());

        // image 任务（None）只核对点数，DPI 变化或缺失都不影响。
        assert!(profile_mismatch(576, None, same_dots(Some(203))).is_none());
        assert!(profile_mismatch(576, None, same_dots(None)).is_none());

        // Typst 任务的 DPI 变化、或者变成未知，都必须拒绝。
        assert!(profile_mismatch(576, Some(rendered), same_dots(Some(203))).is_some());
        assert!(profile_mismatch(576, Some(rendered), same_dots(None)).is_some());

        // 点数变化优先按打印头宽度报错。
        let failure = profile_mismatch(
            576,
            Some(rendered),
            PrinterProfile {
                head_dots: 384,
                dpi: Some(300),
            },
        )
        .unwrap();
        assert!(failure.message.contains("576"));
        assert!(failure.message.contains("384"));
    }

    #[test]
    fn a_changed_dpi_is_a_failure_with_both_values() {
        let failure = profile_changed(
            PrinterProfile {
                head_dots: 576,
                dpi: Some(300),
            },
            PrinterProfile {
                head_dots: 576,
                dpi: Some(203),
            },
        );
        assert_eq!(failure.stage, FailureStage::Print);
        assert_eq!(failure.reason, FailureReason::Internal);
        assert!(failure.message.contains("300"));
        assert!(failure.message.contains("203"));
    }
}
