//! Process composition root for shared finite CPU and I/O work.
use ilium_execution::{
    Client, ClientLimits, Execution, ExecutionConfig, JobCost, LaneConfig, QuotaGroup, QuotaLimits,
    RejectReason, ShutdownMode, StartError, WorkerPriority,
};
use std::{
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
const MIB: usize = 1024 * 1024;
const GENERAL_RESULT_BYTES: usize = 768 * MIB;
/// Input declarations shared by every general child client. This is an
/// accounting ceiling, not an allocation. It must stay far above what the
/// long-lived holds (terminal parser, background animation) keep charged.
const GENERAL_INPUT_BYTES: usize = 4096 * MIB;
const AMBIENT_RESULT_BYTES: usize = 640 * MIB;
const CPU_THREADS: usize = 2;
const IO_THREADS: usize = 4;
const SERVICE_THREADS: usize = 1;
// The selected feature owners outside this bank contribute 27 roles:
// clipboard3, media1, presenter1, animation1, GPU probe1, icons1, voice4, video10,
// and up to five Spectrum capture roles (analysis plus helper/reader or the
// platform's two/four declared CPAL stream roles).
// Supervisor/logger/input add3, the opener reaper1, and the existing Tokio
// runtime6. Derive the ceiling from the actual bank configuration; retiring
// owners compete with these same roles and the unchanged4096 MiB allowance.
// This declared scenario does not bound unadmitted libraries or allocator RSS.
const PROCESS_WORKER_THREADS: usize = CPU_THREADS + IO_THREADS + SERVICE_THREADS + 27 + 3 + 1 + 6;
// The optional parser-state/snapshot pool is controlled by terminal settings.
// Keep shared storage custody without a second aggregate ceiling when that pool is Off.
const PROCESS_WORKER_BYTES: usize = 4096 * MIB;
pub(crate) const CONVERSION_INPUT_BYTES: usize = 4096 * MIB;
pub(crate) const TERMINAL_STORAGE_BYTES: usize = usize::MAX;
pub(crate) const TERMINAL_REPLACEMENT_HEADROOM: usize = 8 * 128 * MIB;

/// Creates the app-owned parser memory governor. Clone it into every parser
/// service belonging to that app; never create one per pane or parser instance.
pub(crate) fn terminal_storage_quota() -> Arc<crate::terminal_parsing::ParserMemoryGovernor> {
    crate::terminal_parsing::ParserMemoryGovernor::new(
        TERMINAL_STORAGE_BYTES,
        TERMINAL_REPLACEMENT_HEADROOM,
    )
}

#[cfg(test)]
pub(crate) fn terminal_storage_quota_with_limit(
    worker_bytes: usize,
) -> Arc<crate::terminal_parsing::ParserMemoryGovernor> {
    let headroom = TERMINAL_REPLACEMENT_HEADROOM.min(worker_bytes / 2);
    crate::terminal_parsing::ParserMemoryGovernor::new(worker_bytes, headroom)
}

pub(crate) fn admission_notification() -> Arc<tokio::sync::Notify> {
    static WAKE: OnceLock<Arc<tokio::sync::Notify>> = OnceLock::new();
    Arc::clone(WAKE.get_or_init(|| Arc::new(tokio::sync::Notify::new())))
}

/// Finite execution owners share this budget; independently retained terminal
/// allocations use `terminal_storage_quota`. Neither ledger replaces lifecycle.
pub(crate) fn process_quota() -> QuotaGroup {
    #[cfg(test)]
    {
        // Each libtest thread models one process. All owners within it share
        // the unchanged root limits; unrelated tests cannot consume them.
        thread_local! { static QUOTA: QuotaGroup = create_process_quota(); }
        QUOTA.with(Clone::clone)
    }
    #[cfg(not(test))]
    {
        static QUOTA: OnceLock<QuotaGroup> = OnceLock::new();
        QUOTA.get_or_init(create_process_quota).clone()
    }
}

fn create_process_quota() -> QuotaGroup {
    let wake = admission_notification();
    QuotaGroup::new_with_admission_wake(
        QuotaLimits {
            clients: 32,
            jobs: 64,
            service_jobs: 1,
            // General children collectively; independent decoder128 +
            // encoder128 MiB retain dedicated headroom.
            input_bytes: CONVERSION_INPUT_BYTES + GENERAL_INPUT_BYTES + 256 * MIB,
            // General result capacity grew for ambient replacement overlap;
            // retain both codec directions' dedicated 128 MiB headroom too.
            result_bytes: GENERAL_RESULT_BYTES + 2 * 128 * MIB + 2 * MIB,
            worker_threads: PROCESS_WORKER_THREADS
                + ilium_animation_js::helper::HelperLimits::default().worker_capacity(),
            // Shared ceiling for selected charged owners; retiring native
            // helpers must retain and compete for their original debit.
            // This is a declaration ceiling, not measured process RSS.
            worker_bytes: PROCESS_WORKER_BYTES,
        },
        move || wake.notify_waiters(),
    )
}

/// The admitting composition root owns the cadence identity; the animation
/// worker only initializes it when an accepted plugin needs a source owner.
pub(crate) struct NativeSourceCadenceOwner {
    quota: QuotaGroup,
    slot: Mutex<Option<Arc<ilium_animation_js::native_source_host::SourceCadence>>>,
}

/// One cadence ledger for every native source consumer in this client process,
/// including preview. It owns no bank, thread or independent quota.
pub(crate) fn native_source_cadence_owner(
    quota: &QuotaGroup,
) -> Result<Arc<NativeSourceCadenceOwner>, String> {
    #[cfg(not(test))]
    static CADENCE: OnceLock<Arc<NativeSourceCadenceOwner>> = OnceLock::new();
    #[cfg(not(test))]
    {
        let owner = Arc::clone(CADENCE.get_or_init(|| {
            Arc::new(NativeSourceCadenceOwner {
                quota: process_quota(),
                slot: Mutex::new(None),
            })
        }));
        if !owner.quota.shares_root(quota) {
            return Err("Foreign native source cadence".to_owned());
        }
        Ok(owner)
    }
    #[cfg(test)]
    {
        thread_local! {
            static CADENCES: std::cell::RefCell<Vec<Arc<NativeSourceCadenceOwner>>> =
                const { std::cell::RefCell::new(Vec::new()) };
        }
        // A libtest thread models one composition root. Explicit isolated
        // roots keep their own ledger across sequential admitted owners too.
        Ok(CADENCES.with(|owners| {
            let mut owners = owners.borrow_mut();
            if let Some(owner) = owners.iter().find(|owner| owner.quota.shares_root(quota)) {
                return Arc::clone(owner);
            }
            let owner = Arc::new(NativeSourceCadenceOwner {
                quota: quota.clone(),
                slot: Mutex::new(None),
            });
            owners.push(Arc::clone(&owner));
            owner
        }))
    }
}

pub(crate) fn native_source_cadence(
    owner: &NativeSourceCadenceOwner,
    quota: &QuotaGroup,
) -> Result<Arc<ilium_animation_js::native_source_host::SourceCadence>, String> {
    if !owner.quota.shares_root(quota) {
        return Err("Foreign native source cadence".to_owned());
    }
    let mut slot = owner
        .slot
        .lock()
        .map_err(|_| "Native source cadence lock poisoned".to_owned())?;
    if let Some(cadence) = slot.as_ref() {
        return Ok(Arc::clone(cadence));
    }
    let cadence = Arc::new(
        ilium_animation_js::native_source_host::SourceCadence::new(owner.quota.clone())
            .map_err(|error| error.to_string())?,
    );
    *slot = Some(Arc::clone(&cadence));
    Ok(cadence)
}

/// Real process bootstrap, before logging or other platform-owned workers.
/// Repeated CLI/client calls preserve the existing quota identity and one
/// permanent supervisor charge. Ordinary fixture-bank startup does not call it.
pub fn bootstrap_process_quota() -> std::io::Result<QuotaGroup> {
    let quota = process_quota();
    ilium_execution::initialize_process_supervisor(&quota).map_err(std::io::Error::other)?;
    Ok(quota)
}

/// CLI bootstrap only, before building its existing runtime. Ordinary client
/// fixture banks must not install a permanent runtime declaration.
pub fn bootstrap_runtime_admission(
    thread_capacity: usize,
    stack_bytes: usize,
) -> std::io::Result<()> {
    ilium_execution::initialize_process_runtime_admission(
        &process_quota(),
        thread_capacity,
        stack_bytes,
    )
    .map(|_| ())
    .map_err(std::io::Error::other)
}

fn shared_admission_group(
    quota: &QuotaGroup,
    identity: &OnceLock<ilium_execution::AdmissionGroup>,
    limits: ClientLimits,
) -> Result<ilium_execution::AdmissionGroup, RejectReason> {
    if let Some(group) = identity.get() {
        return Ok(group.clone());
    }
    let group = quota.admission_group(limits)?;
    // Losing concurrent registrations never escape as independent identities.
    let _ = identity.set(group);
    identity.get().cloned().ok_or(RejectReason::InvalidCost)
}

pub(crate) fn general_admission_group() -> Result<ilium_execution::AdmissionGroup, RejectReason> {
    let limits = ClientLimits {
        jobs: 60,
        service_jobs: 1,
        input_bytes: GENERAL_INPUT_BYTES,
        result_bytes: GENERAL_RESULT_BYTES,
    };
    #[cfg(test)]
    {
        thread_local! { static GENERAL: OnceLock<ilium_execution::AdmissionGroup> = const { OnceLock::new() }; }
        GENERAL.with(|identity| shared_admission_group(&process_quota(), identity, limits))
    }
    #[cfg(not(test))]
    {
        static GENERAL: OnceLock<ilium_execution::AdmissionGroup> = OnceLock::new();
        shared_admission_group(&process_quota(), &GENERAL, limits)
    }
}

pub(crate) enum CodecDirection {
    Decoder,
    Encoder,
}
struct CodecAdmissionGroups {
    quota: QuotaGroup,
    decoder: OnceLock<ilium_execution::AdmissionGroup>,
    encoder: OnceLock<ilium_execution::AdmissionGroup>,
}
impl CodecAdmissionGroups {
    fn new(quota: QuotaGroup) -> Arc<Self> {
        Arc::new(Self {
            quota,
            decoder: OnceLock::new(),
            encoder: OnceLock::new(),
        })
    }
    fn group(
        &self,
        direction: CodecDirection,
    ) -> Result<ilium_execution::AdmissionGroup, RejectReason> {
        let identity = match direction {
            CodecDirection::Decoder => &self.decoder,
            CodecDirection::Encoder => &self.encoder,
        };
        shared_admission_group(
            &self.quota,
            identity,
            ClientLimits {
                jobs: 2,
                service_jobs: 0,
                input_bytes: 128 * MIB,
                result_bytes: 128 * MIB,
            },
        )
    }
}
fn process_codec_groups() -> Arc<CodecAdmissionGroups> {
    #[cfg(test)]
    {
        thread_local! {
            static CODECS: Arc<CodecAdmissionGroups> =
                CodecAdmissionGroups::new(process_quota());
        }
        CODECS.with(Arc::clone)
    }
    #[cfg(not(test))]
    {
        static CODECS: OnceLock<Arc<CodecAdmissionGroups>> = OnceLock::new();
        Arc::clone(CODECS.get_or_init(|| CodecAdmissionGroups::new(process_quota())))
    }
}
pub(crate) fn codec_admission_group(
    direction: CodecDirection,
) -> Result<ilium_execution::AdmissionGroup, RejectReason> {
    process_codec_groups().group(direction)
}

pub struct ClientExecution {
    execution: Execution,
    general: Client,
    location_search: Client,
    codec_groups: Arc<CodecAdmissionGroups>,
    terminal_storage: Arc<crate::terminal_parsing::ParserMemoryGovernor>,
}

#[path = "execution_shutdown.rs"]
mod execution_shutdown;
pub use execution_shutdown::ClientExecutionShutdownError;

#[cfg(test)]
#[path = "execution_shutdown_tests.rs"]
mod execution_shutdown_tests;

/// Initialized identities and the actual partial bank survive every refusal.
#[derive(Default)]
struct ClientStartupState {
    execution: Option<Execution>,
    general: Option<Client>,
    location_search: Option<Client>,
    codec_groups: Option<Arc<CodecAdmissionGroups>>,
    primary: Option<StartError>,
    observation: Option<Result<ilium_execution::JoinReport, ilium_execution::JoinUseError>>,
}
impl ClientStartupState {
    fn bootstrap(&mut self) {
        self.codec_groups = Some(process_codec_groups());
        self.bootstrap_in(process_quota(), general_admission_group());
    }
    fn bootstrap_in(
        &mut self,
        quota: QuotaGroup,
        aggregate: Result<ilium_execution::AdmissionGroup, RejectReason>,
    ) {
        tokenizers::utils::parallelism::set_parallelism(false);
        // The unchanged aggregate identity requires no physical bank yet.
        let aggregate = match aggregate {
            Ok(aggregate) => aggregate,
            Err(reason) => {
                self.primary = Some(StartError::Admission(reason));
                return;
            }
        };
        if let Err(error) = self.populate(quota, bank_config(), &aggregate) {
            self.primary = Some(error);
            self.observe_cleanup_background(Instant::now() + Duration::from_secs(5));
        }
    }
    fn populate(
        &mut self,
        quota: QuotaGroup,
        config: ExecutionConfig,
        aggregate: &ilium_execution::AdmissionGroup,
    ) -> Result<(), StartError> {
        match Execution::start_with_custody(quota, config) {
            Ok(execution) => self.execution = Some(execution),
            Err(failure) => {
                let (error, execution) = failure.into_parts();
                self.execution = execution;
                return Err(error);
            }
        }
        self.general = Some(
            self.execution
                .as_ref()
                .expect("started bank")
                .client_in_group(
                    aggregate,
                    ClientLimits {
                        jobs: 60,
                        service_jobs: 1,
                        input_bytes: GENERAL_INPUT_BYTES,
                        result_bytes: GENERAL_RESULT_BYTES,
                    },
                )
                .map_err(StartError::Admission)?,
        );
        self.location_search = Some(
            self.general
                .as_ref()
                .expect("general original admitted")
                .child(ClientLimits {
                    jobs: 1,
                    service_jobs: 0,
                    input_bytes: 16 * MIB,
                    result_bytes: 4 * MIB,
                })
                .map_err(StartError::Admission)?,
        );
        Ok(())
    }
    fn observe_cleanup_background(&mut self, deadline: Instant) {
        let Some(execution) = self.execution.as_mut() else {
            return;
        };
        execution.request_shutdown(ShutdownMode::Cancel);
        let observation = execution.join_until_background(deadline);
        let complete = matches!(&observation, Ok(report) if report.shutdown_complete);
        self.observation = Some(observation);
        if complete {
            // No semantic jobs are accepted during populate. Release every
            // initialized identity only after the original bank physically joined.
            self.location_search = None;
            self.general = None;
            self.execution = None;
        }
    }
    fn finish_cancelled_bootstrap(&mut self) {
        // Startup accepted no jobs. Keep the actual bank on this existing
        // runtime blocking owner until its native workers physically exit.
        while self.execution.is_some() {
            self.observe_cleanup_background(Instant::now() + Duration::from_secs(5));
        }
    }
}

struct StartupTransfer(std::sync::mpsc::SyncSender<()>);
impl StartupTransfer {
    fn accept(self) {
        let _ = self.0.send(());
    }
}
// Dropping the sender means cancellation. The bootstrap owner, rather than a
// detached result or a second observer task, owns and joins the actual bank.
struct StartupBackground {
    state: Arc<Mutex<ClientStartupState>>,
    transferred: bool,
}
impl Drop for StartupBackground {
    fn drop(&mut self) {
        if !self.transferred {
            self.state
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .finish_cancelled_bootstrap();
        }
    }
}

/// A lost observer or failed join retains the actual bank, not just its text.
pub struct ClientExecutionStartError {
    state: Arc<Mutex<ClientStartupState>>,
    observer: Option<tokio::task::JoinError>,
}
impl ClientExecutionStartError {
    pub fn with_primary_error<R>(&self, inspect: impl FnOnce(Option<&StartError>) -> R) -> R {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        inspect(state.primary.as_ref())
    }
    pub fn retains_execution(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .execution
            .is_some()
    }
    pub fn is_retryable_busy(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        self.observer.is_none()
            && state.execution.is_none()
            && state.general.is_none()
            && state.location_search.is_none()
            && matches!(
                state.primary,
                Some(StartError::Admission(RejectReason::Busy))
            )
    }
    /// Explicit exceptional observation on a background owner, never the UI.
    pub fn observe_cleanup_background(&self, deadline: Instant) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.observe_cleanup_background(deadline);
        state.execution.is_none()
    }
}
impl std::fmt::Debug for ClientExecutionStartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        f.debug_struct("ClientExecutionStartError")
            .field("primary", &state.primary)
            .field("partial_bank_retained", &state.execution.is_some())
            .field("cleanup_observation", &state.observation)
            .field("observer", &self.observer)
            .finish()
    }
}
impl std::fmt::Display for ClientExecutionStartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(primary) = &state.primary {
            write!(f, "client bank startup: {primary}")?;
        }
        if let Some(observer) = &self.observer {
            write!(f, "; startup observer failed: {observer}")?;
        }
        if state.execution.is_some() {
            f.write_str("; actual partial bank retained")?;
        }
        Ok(())
    }
}
impl std::error::Error for ClientExecutionStartError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.observer.as_ref().map(|error| error as _)
    }
}

// One source of truth for constructor and selected-composition admission.
fn bank_config() -> ExecutionConfig {
    let bank = |threads, resident_bytes_per_thread| LaneConfig {
        threads,
        queue_slots: if threads == 0 { 0 } else { 16 },
        priority: Some(WorkerPriority::BelowNormal),
        resident_bytes_per_thread,
    };
    ExecutionConfig {
        cpu: bank(CPU_THREADS, 64 * MIB),
        io: bank(IO_THREADS, MIB),
        service: LaneConfig {
            threads: SERVICE_THREADS,
            queue_slots: 1,
            // Terminal parsing is the sole service-lane owner and directly
            // gates first content in a selected pane; keep it at inherited
            // interactive priority while bulk CPU/I/O workers remain lowered.
            priority: None,
            resident_bytes_per_thread: 128 * MIB,
        },
    }
}

pub(crate) async fn retry_startup_busy<T>(
    mut admit: impl FnMut() -> Result<T, RejectReason>,
) -> Result<T, RejectReason> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match admit() {
            Err(RejectReason::Busy) if tokio::time::Instant::now() < deadline => {
                // Unlocking a short accounting transaction does not release a
                // debit or emit a capacity notification. Yield through Tokio.
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            result => return result,
        }
    }
}

impl ClientExecution {
    /// Bootstrap only: creates seven bank threads before interaction.
    /// Production calls bootstrap_process_quota before logging; independent
    /// fixture banks do not designate the process supervisor. Interactive
    /// codecs use this bank with the original directional admission groups.
    pub fn start() -> Result<Self, ClientExecutionStartError> {
        let mut state = ClientStartupState::default();
        state.bootstrap();
        Self::finish_startup(Arc::new(Mutex::new(state)), None)
    }
    /// Native bootstrap runs off the interactive loop on its existing runtime.
    /// Only completion transfers through the observer; the shared slot owns
    /// all initialized originals even if the observer returns an error.
    pub async fn start_async() -> Result<Self, ClientExecutionStartError> {
        // Resolve identities on the caller before transferring bootstrap to
        // the native observer; that thread must not invent another root.
        let quota = process_quota();
        let aggregate = general_admission_group();
        let codec_groups = process_codec_groups();
        Self::start_async_with(
            move |state| {
                state.codec_groups = Some(codec_groups);
                state.bootstrap_in(quota, aggregate);
            },
            || {},
        )
        .await
    }
    async fn start_async_with(
        bootstrap: impl FnOnce(&mut ClientStartupState) + Send + 'static,
        finished: impl FnOnce() + Send + 'static,
    ) -> Result<Self, ClientExecutionStartError> {
        let state = Arc::new(Mutex::new(ClientStartupState::default()));
        let background = Arc::clone(&state);
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (transfer_tx, transfer_rx) = std::sync::mpsc::sync_channel(1);
        let transfer = StartupTransfer(transfer_tx);
        let observer = tokio::task::spawn_blocking(move || {
            let mut owner = StartupBackground {
                state: background,
                transferred: false,
            };
            bootstrap(
                &mut owner
                    .state
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()),
            );
            let announced = ready_tx.send(()).is_ok();
            owner.transferred = announced && transfer_rx.recv().is_ok();
            drop(owner);
            finished();
        });
        if ready_rx.await.is_err() {
            // The native bootstrap panicked: the exact shared slots survive
            // through the typed observer error, including poisoned state.
            return Self::finish_startup(state, observer.await.err());
        }
        let result = Self::finish_startup(state, None);
        transfer.accept();
        result
    }
    fn finish_startup(
        state: Arc<Mutex<ClientStartupState>>,
        observer: Option<tokio::task::JoinError>,
    ) -> Result<Self, ClientExecutionStartError> {
        if observer.is_some() {
            return Err(ClientExecutionStartError { state, observer });
        }
        let mut original = state.lock().unwrap_or_else(|error| error.into_inner());
        if original.primary.is_some() {
            drop(original);
            return Err(ClientExecutionStartError {
                state,
                observer: None,
            });
        }
        // Every fallible admission stored its owner before the next stage.
        let execution = original.execution.take().expect("completed bank bootstrap");
        let general = original
            .general
            .take()
            .expect("completed general admission");
        let location_search = original
            .location_search
            .take()
            .expect("completed location admission");
        let codec_groups = original
            .codec_groups
            .take()
            .expect("originating codec identities captured before bank bootstrap");
        Ok(Self {
            execution,
            general,
            location_search,
            codec_groups,
            terminal_storage: terminal_storage_quota(),
        })
    }
    pub fn client(&self, limits: ClientLimits) -> Result<Client, RejectReason> {
        self.general.child(limits)
    }
    /// Startup can race active workers' short accounting transaction. Preserve
    /// nonblocking admission and retry only that transient mutex refusal.
    pub async fn client_when_ready(&self, limits: ClientLimits) -> Result<Client, RejectReason> {
        retry_startup_busy(|| self.client(limits)).await
    }
    /// Conversion has its own aggregate so long-lived general work cannot
    /// consume its allowance. The common process root still accounts for both.
    pub async fn conversion_client_when_ready(
        &self,
        limits: ClientLimits,
    ) -> Result<Client, RejectReason> {
        retry_startup_busy(|| self.execution.client(limits)).await
    }
    /// Shares the execution bank's bounded CPU disposal owner with adapters
    /// that retain admitted input after interactive processing completes.
    pub fn retirement(&self) -> ilium_execution::RetirementHandle {
        self.execution.retirement()
    }
    /// One finite parser allocation ledger shared by all terminal parsers in
    /// this app. Cloned storage leases retain the ledger through retirement.
    pub(crate) fn terminal_storage(&self) -> Arc<crate::terminal_parsing::ParserMemoryGovernor> {
        Arc::clone(&self.terminal_storage)
    }
    /// Codec jobs share the existing CPU queue but retain their independent
    /// process-wide decoder/encoder envelopes. Do not nest either under the
    /// general client's aggregate or create another physical bank.
    pub(crate) fn ipc_preparation(
        &self,
        outbound: Client,
    ) -> Result<crate::ipc_preparation::IpcPreparation, RejectReason> {
        if !outbound
            .quota_group()
            .shares_root(&self.general.quota_group())
        {
            return Err(RejectReason::InvalidCost);
        }
        if !outbound.is_open() {
            return Err(RejectReason::Closed);
        }
        let decoder_group = self.codec_groups.group(CodecDirection::Decoder)?;
        let encoder_group = self.codec_groups.group(CodecDirection::Encoder)?;
        let decoder = self
            .execution
            .client_in_group(&decoder_group, crate::ipc_preparation::codec_limits())?;
        let encoder = self
            .execution
            .client_in_group(&encoder_group, crate::ipc_preparation::codec_limits())?;
        Ok(crate::ipc_preparation::IpcPreparation::new(
            decoder, encoder, outbound,
        ))
    }
    /// One child of the existing aggregate general client; no ambient bank or
    /// quota is created. Adapter peaks must fit explicit job/storage admission.
    pub fn ambient_resources(
        &self,
    ) -> Result<ilium_ambient::resources::AmbientResources, RejectReason> {
        let finite = self.client(ClientLimits {
            jobs: 4,
            service_jobs: 0,
            // Generic image preparation conservatively charges up to 36 bytes
            // per source pixel for decoder/orientation/resize overlap. This
            // admits one ordinary 4K photo without weakening the shared
            // execution bank's aggregate quota.
            input_bytes: 384 * MIB,
            // Wikipedia transitions retain the current and prefetched
            // articles plus old and new renderer layouts (576 MiB declared).
            // Keep headroom for that overlap inside the process-root 768 MiB.
            result_bytes: AMBIENT_RESULT_BYTES,
        })?;
        Ok(ilium_ambient::resources::AmbientResources::new(finite))
    }
    /// Clones the one geocoding tenant on this execution's existing I/O bank.
    /// A blocked lookup keeps its job charged across picker replacement.
    pub fn location_search(&self) -> Client {
        self.location_search.clone()
    }
    /// Clone this one client identity for Markdown, source windows and syntax.
    /// All adapters share its existing aggregate credits and physical bank.
    pub fn documents(&self) -> Result<Client, RejectReason> {
        self.client(ClientLimits {
            jobs: 8,
            service_jobs: 0,
            input_bytes: 384 * MIB,
            result_bytes: 256 * MIB,
        })
    }
    pub fn terminal_parser(&self) -> Result<Client, RejectReason> {
        self.client(ClientLimits {
            jobs: 1,
            service_jobs: 1,
            input_bytes: 128 * MIB,
            result_bytes: 2 * MIB,
        })
    }
    /// The fixed banks do computation; this single tracked blocking task only
    /// observes their actual joins. A deadline never claims a hung worker exited.
    pub async fn shutdown(self) -> Result<(), std::io::Error> {
        execution_shutdown::shutdown(self, Instant::now() + Duration::from_secs(5)).await
    }
}
/// Conservative peak declaration includes library temporary allocations;
/// allocator/RSS limits remain cooperative rather than enforced by an arena.
pub(crate) const DOCUMENT_COST: JobCost = JobCost {
    input_bytes: 64 * MIB,
    result_bytes: 32 * MIB,
};

/// One real bank per fixture thread. Constructors within a test clone its
/// identity; unrelated tests cannot spend its bounded admission credits.
#[cfg(test)]
fn test_bank() -> Arc<std::sync::Mutex<(ClientExecution, Client)>> {
    thread_local! {
        static BANK: Arc<std::sync::Mutex<(ClientExecution, Client)>> = Arc::new(create_test_bank());
    }
    BANK.with(Arc::clone)
}

#[cfg(test)]
fn create_test_bank() -> std::sync::Mutex<(ClientExecution, Client)> {
    // Nonblocking admission may race another fixture's quota update. Retry
    // only Busy during bootstrap; limits and structural failures stay fatal.
    let deadline = Instant::now() + Duration::from_secs(5);
    let execution = loop {
        match ClientExecution::start() {
            Ok(execution) => break execution,
            Err(error) if error.is_retryable_busy() && Instant::now() < deadline => {
                std::thread::yield_now();
            }
            Err(error) => panic!("shared test bank startup: {error}"),
        }
    };
    let client = loop {
        match execution.client(ClientLimits {
            jobs: 64,
            service_jobs: 0,
            input_bytes: 512 * MIB,
            result_bytes: 512 * MIB,
        }) {
            Ok(client) => break client,
            Err(RejectReason::Busy) if Instant::now() < deadline => std::thread::yield_now(),
            Err(error) => panic!("shared test client admission: {error:?}"),
        }
    };
    std::sync::Mutex::new((execution, client))
}

#[cfg(test)]
pub(crate) fn test_client() -> Client {
    test_bank()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .1
        .clone()
}

/// Outbound-request fixtures must not compete with unrelated document jobs.
/// This bank has no native workers: only the real bounded external admission
/// path is exercised, with the same per-client limits used in production.
#[cfg(test)]
pub(crate) fn test_request_bank() -> (Execution, Client) {
    let limits = crate::ipc_preparation::request_limits();
    let quota = QuotaGroup::new(QuotaLimits {
        // One app identity and one explicitly narrowed test child.
        clients: 2,
        jobs: limits.jobs,
        service_jobs: 0,
        input_bytes: limits.input_bytes,
        result_bytes: limits.result_bytes,
        worker_threads: 0,
        worker_bytes: MIB,
    });
    let execution = Execution::admission_only(quota).expect("isolated request admission bank");
    let client = execution.client(limits).expect("isolated request tenant");
    (execution, client)
}

/// Retention assertions require a distinct tenant within the same test bank.
/// Ordinary fixtures in that test continue to clone one general identity.
#[cfg(test)]
pub(crate) fn test_document_client() -> Client {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let result = test_bank()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .0
            .documents();
        match result {
            Ok(client) => return client,
            Err(RejectReason::Busy) if Instant::now() < deadline => std::thread::yield_now(),
            Err(error) => panic!("document test tenant admission: {error:?}"),
        }
    }
}

#[cfg(test)]
mod composition_tests {
    use super::*;

    #[test]
    fn conversion_capacity_coexists_with_existing_general_and_codec_budgets() {
        let root = create_process_quota().snapshot().limits;
        let general = general_admission_group()
            .expect("general admission")
            .usage()
            .limits;
        assert!(root.input_bytes >= (4096 + 784) * MIB);
        assert_eq!(general.input_bytes, GENERAL_INPUT_BYTES);
    }

    #[test]
    fn general_work_and_conversion_reserve_and_release_independently() {
        let quota = create_process_quota();
        let general_limits = ClientLimits {
            jobs: 4,
            service_jobs: 1,
            input_bytes: GENERAL_INPUT_BYTES,
            result_bytes: GENERAL_RESULT_BYTES,
        };
        let group = quota.admission_group(general_limits).unwrap();
        let mut execution = Execution::start(quota.clone(), bank_config()).unwrap();
        let general = execution.client_in_group(&group, general_limits).unwrap();
        let conversion = execution
            .client(ClientLimits {
                jobs: 1,
                service_jobs: 0,
                input_bytes: CONVERSION_INPUT_BYTES,
                result_bytes: 2 * MIB,
            })
            .unwrap();
        let other = general
            .try_reserve_external(JobCost {
                input_bytes: 512 * MIB,
                result_bytes: MIB,
            })
            .unwrap();
        let convert = conversion
            .try_reserve_external(JobCost {
                input_bytes: 2048 * MIB,
                result_bytes: MIB,
            })
            .unwrap();
        assert_eq!(quota.snapshot().input_bytes, 2560 * MIB);
        assert_eq!(conversion.significant_reservations().len(), 2);
        drop(convert);
        assert_eq!(quota.snapshot().input_bytes, 512 * MIB);
        drop(other);
        assert_eq!(quota.snapshot().input_bytes, 0);
        assert!(conversion.significant_reservations().is_empty());
        execution.request_shutdown(ShutdownMode::Cancel);
        execution
            .join_until_background(Instant::now() + Duration::from_secs(5))
            .unwrap();
    }

    #[test]
    fn parallel_fixture_process_credits_are_isolated_but_local_clones_share_limits() {
        let quota = process_quota();
        let baseline = quota.snapshot().worker_bytes;
        let storage = quota.reserve_external_storage(1024).unwrap();
        assert_eq!(process_quota().snapshot().worker_bytes, baseline + 1024);
        std::thread::spawn(move || {
            assert_eq!(process_quota().snapshot().worker_bytes, 0);
            let local = process_quota().reserve_external_storage(2048).unwrap();
            assert_eq!(process_quota().snapshot().worker_bytes, 2048);
            drop(local);
            assert_eq!(process_quota().snapshot().worker_bytes, 0);
        })
        .join()
        .unwrap();
        assert_eq!(quota.snapshot().worker_bytes, baseline + 1024);
        drop(storage);
        assert_eq!(quota.snapshot().worker_bytes, baseline);
    }

    #[tokio::test]
    async fn startup_retries_only_transient_accounting_busy() {
        let mut attempts = 0;
        let admitted = retry_startup_busy(|| {
            attempts += 1;
            if attempts < 3 {
                Err(RejectReason::Busy)
            } else {
                Ok(42)
            }
        })
        .await
        .unwrap();
        assert_eq!(admitted, 42);
        assert_eq!(attempts, 3);
        let mut attempts = 0;
        assert_eq!(
            retry_startup_busy::<()>(|| {
                attempts += 1;
                Err(RejectReason::ClientLimit)
            })
            .await,
            Err(RejectReason::ClientLimit)
        );
        assert_eq!(attempts, 1);
    }

    #[test]
    fn outbound_fixture_admission_is_isolated_without_native_workers() {
        let (mut first_bank, first) = test_request_bank();
        let (mut second_bank, second) = test_request_bank();
        assert!(!first.quota_group().shares_root(&second.quota_group()));
        assert_eq!(first.quota_group().snapshot().worker_threads, 0);
        assert!(matches!(
            first.try_reserve(
                ilium_execution::Lane::Cpu,
                JobCost {
                    input_bytes: 4096,
                    result_bytes: 4096
                }
            ),
            Err(RejectReason::InvalidCost)
        ));
        let held: Vec<_> = (0..crate::ipc_preparation::request_limits().jobs)
            .map(|_| crate::ipc_preparation::reserve_request(&first, 4096).unwrap())
            .collect();
        assert!(matches!(
            crate::ipc_preparation::reserve_request(&first, 4096),
            Err(RejectReason::JobLimit)
        ));
        let other = crate::ipc_preparation::reserve_request(&second, 4096)
            .expect("another app retains its independent bounded request capacity");
        drop(other);
        drop(held);
        first_bank.request_shutdown(ShutdownMode::Cancel);
        second_bank.request_shutdown(ShutdownMode::Cancel);
        assert!(matches!(
            crate::ipc_preparation::reserve_request(&first, 4096),
            Err(RejectReason::Closed)
        ));
        let deadline = Instant::now() + Duration::from_secs(5);
        first_bank.join_until_background(deadline).unwrap();
        second_bank.join_until_background(deadline).unwrap();
    }

    #[test]
    fn terminal_parser_lane_keeps_inherited_interactive_priority() {
        let config = bank_config();
        assert_eq!(config.service.threads, 1);
        assert_eq!(config.service.priority, None);
        assert_eq!(config.cpu.priority, Some(WorkerPriority::BelowNormal));
        assert_eq!(config.io.priority, Some(WorkerPriority::BelowNormal));
    }

    #[test]
    fn ambient_storage_admits_wikipedia_replacement_overlap() {
        let quota = QuotaGroup::new(QuotaLimits {
            clients: 8,
            jobs: 64,
            service_jobs: 1,
            input_bytes: 768 * MIB,
            result_bytes: 768 * MIB,
            worker_threads: 1,
            // Immutable article storage is charged to the unchanged process worker-byte budget.
            worker_bytes: PROCESS_WORKER_BYTES,
        });
        let general_limits = ClientLimits {
            jobs: 60,
            service_jobs: 1,
            input_bytes: 512 * MIB,
            result_bytes: GENERAL_RESULT_BYTES,
        };
        let general_group = quota.admission_group(general_limits).unwrap();
        let disabled_lane = LaneConfig {
            threads: 0,
            queue_slots: 0,
            priority: None,
            resident_bytes_per_thread: 0,
        };
        let execution = Execution::start(
            quota.clone(),
            ExecutionConfig {
                cpu: LaneConfig {
                    threads: 1,
                    queue_slots: 1,
                    priority: None,
                    resident_bytes_per_thread: MIB,
                },
                io: disabled_lane,
                service: disabled_lane,
            },
        )
        .unwrap();
        let general = execution
            .client_in_group(&general_group, general_limits)
            .unwrap();
        let location_search = general
            .child(ClientLimits {
                jobs: 1,
                service_jobs: 0,
                input_bytes: 16 * MIB,
                result_bytes: 4 * MIB,
            })
            .unwrap();
        let client_execution = ClientExecution {
            execution,
            general,
            location_search,
            codec_groups: CodecAdmissionGroups::new(quota.clone()),
            terminal_storage: terminal_storage_quota(),
        };
        let resources = client_execution.ambient_resources().unwrap();
        let before_storage = quota.snapshot().worker_bytes;
        let charges = [192, 96, 192, 96].map(|mib| {
            resources
                .reserve_storage(mib * MIB)
                .unwrap_or_else(|reason| panic!("Wikipedia overlap admission: {reason:?}"))
        });
        assert_eq!(quota.snapshot().worker_bytes, before_storage + 576 * MIB);
        drop(charges);
        drop(resources);
        let ClientExecution { mut execution, .. } = client_execution;
        execution.request_shutdown(ShutdownMode::Cancel);
        let joined = execution
            .join_until_background(Instant::now() + Duration::from_secs(5))
            .unwrap();
        assert_eq!(joined.remaining_workers, 0);
    }

    #[test]
    fn historical_selected_subset_preserves_storage_boundary() {
        let quota = QuotaGroup::new(QuotaLimits {
            worker_threads: 16,
            worker_bytes: 2304 * MIB,
            clients: 0,
            jobs: 0,
            service_jobs: 0,
            input_bytes: 0,
            result_bytes: 0,
        });
        let bank = quota.reserve_external_worker(5, 258 * MIB).unwrap();
        let parser = quota.reserve_external_storage(512 * MIB).unwrap();
        let clipboard = quota.reserve_external_worker(3, 264 * MIB).unwrap();
        let media = quota.reserve_external_worker(1, 400 * MIB).unwrap();
        let icons = quota.reserve_external_worker(1, 512 * MIB).unwrap();
        let presenter = quota.reserve_external_worker(1, 96 * MIB).unwrap();
        let frames = quota.reserve_external_storage(97 * MIB).unwrap();
        let retiring_animation = quota.reserve_external_worker(4, 96 * MIB).unwrap();
        assert_eq!(quota.snapshot().worker_threads, 15);
        assert!(matches!(
            quota.reserve_external_storage(128 * MIB),
            Err(RejectReason::WorkerBytes)
        ));
        drop((
            bank,
            parser,
            clipboard,
            media,
            icons,
            presenter,
            frames,
            retiring_animation,
        ));
        assert_eq!(quota.snapshot().worker_bytes, 0);
        assert_eq!(quota.snapshot().worker_threads, 0);
    }

    #[test]
    fn actual_bank_admission_fits_selected_roles_and_releases_after_native_join() {
        let quota = QuotaGroup::new(QuotaLimits {
            clients: 32,
            jobs: 64,
            service_jobs: 1,
            input_bytes: 768 * MIB,
            result_bytes: 768 * MIB,
            worker_threads: PROCESS_WORKER_THREADS,
            worker_bytes: PROCESS_WORKER_BYTES,
        });
        let config = bank_config();
        let bank_threads = config.cpu.threads + config.io.threads + config.service.threads;
        let mut execution = Execution::start(quota.clone(), config).unwrap();
        assert_eq!(quota.snapshot().worker_threads, bank_threads);
        // Other roles are declared here; their actual engines/children are
        // covered by separate lifecycle qualification. This bank is native.
        let others = quota
            .reserve_external_worker(PROCESS_WORKER_THREADS - bank_threads, 3191 * MIB)
            .unwrap();
        assert_eq!(quota.snapshot().worker_threads, PROCESS_WORKER_THREADS);
        assert!(matches!(
            quota.reserve_external_worker(1, 1),
            Err(RejectReason::WorkerLimit)
        ));
        drop(others);
        execution.request_shutdown(ShutdownMode::Drain);
        let joined = execution
            .join_until_background(Instant::now() + Duration::from_secs(5))
            .unwrap();
        assert_eq!(joined.remaining_workers, 0);
        drop(execution);
        assert_eq!(quota.snapshot().worker_threads, 0);
    }

    #[test]
    fn selected_single_video_owner_declarations_fit_and_release() {
        let quota = QuotaGroup::new(QuotaLimits {
            worker_threads: PROCESS_WORKER_THREADS,
            worker_bytes: PROCESS_WORKER_BYTES,
            clients: 0,
            jobs: 0,
            service_jobs: 0,
            input_bytes: 0,
            result_bytes: 0,
        });
        // Source-grounded declarations, not a claim that every owner is active
        // simultaneously or that unadmitted library threads are accounted here.
        let config = bank_config();
        let bank_threads = config.cpu.threads + config.io.threads + config.service.threads;
        let bank_bytes = config.cpu.threads * config.cpu.resident_bytes_per_thread
            + config.io.threads * config.io.resident_bytes_per_thread
            + config.service.threads * config.service.resident_bytes_per_thread;
        let bank = quota
            .reserve_external_worker(bank_threads, bank_bytes)
            .unwrap();
        let parser = quota.reserve_external_storage(512 * MIB).unwrap();
        let clipboard = quota.reserve_external_worker(3, 264 * MIB).unwrap();
        let media = quota.reserve_external_worker(1, 400 * MIB).unwrap();
        let presenter = quota.reserve_external_worker(1, 96 * MIB).unwrap();
        let presentation = quota.reserve_external_storage(97 * MIB).unwrap();
        let animation = quota.reserve_external_worker(1, 0).unwrap();
        let animation_frames = quota.reserve_external_storage(3 * 24 * MIB).unwrap();
        let icons = quota.reserve_external_worker(1, 512 * MIB).unwrap();
        let voice = quota.reserve_external_worker(4, 70 * MIB).unwrap();
        let voice_custody = quota.reserve_external_storage(128 * 1024).unwrap();
        let video = quota.reserve_external_worker(10, 1064 * MIB).unwrap();
        let video_storage = quota.reserve_external_storage(104 * MIB).unwrap();
        // Match the process declaration above: GPU probe2 MiB stack, and
        // Spectrum analysis2 MiB plus its largest4 MiB callback declaration
        // across supported platforms (five roles including analysis).
        let gpu_probe = quota.reserve_external_worker(1, 2 * MIB).unwrap();
        let spectrum = quota.reserve_external_worker(5, 6 * MIB).unwrap();
        assert_eq!(quota.snapshot().worker_threads, bank_threads + 27);
        assert_eq!(
            quota.snapshot().worker_bytes,
            3199 * MIB + bank_bytes + 128 * 1024
        );
        // These real bootstrap declarations are additive to the
        // selected census from the constructor configuration. The4096 MiB
        // storage ceiling stays fixed; codecs add no separate bank thread.
        let supervisor_bytes = ilium_platform::owned_worker::supervisor_declared_bytes();
        let log_path = std::path::Path::new("selected-session.log");
        let supervisor = quota.reserve_external_worker(1, supervisor_bytes).unwrap();
        let logger = quota
            .reserve_external_worker(1, ilium_logging::LOGGER_STACK_BYTES)
            .unwrap();
        let logger_storage = quota
            .reserve_external_storage(ilium_logging::logger_storage_bytes(log_path).unwrap())
            .unwrap();
        let input = quota
            .reserve_external_worker(1, crate::terminal_input_owner::INPUT_STACK_BYTES)
            .unwrap();
        let input_storage = quota
            .reserve_external_storage(crate::terminal_input_owner::input_storage_bytes())
            .unwrap();
        // Match the external owner's full resident declaration, including
        // its requested stack and bounded child registry. The existing Tokio
        // runtime admits its six async/blocking roles before construction.
        let opener_bytes = crate::external_open::REAPER_BYTES;
        let opener = quota.reserve_external_worker(1, opener_bytes).unwrap();
        let runtime_bytes = 6 * 2 * MIB;
        let runtime = quota.reserve_external_worker(6, runtime_bytes).unwrap();
        assert_eq!(quota.snapshot().worker_threads, PROCESS_WORKER_THREADS);
        assert_eq!(
            quota.snapshot().worker_bytes,
            3199 * MIB
                + bank_bytes
                + 128 * 1024
                + supervisor_bytes
                + ilium_logging::LOGGER_STACK_BYTES
                + ilium_logging::logger_storage_bytes(log_path).unwrap()
                + crate::terminal_input_owner::INPUT_STACK_BYTES
                + crate::terminal_input_owner::input_storage_bytes()
                + opener_bytes
                + runtime_bytes
        );
        // A free native domain slot cannot bypass shared physical admission.
        assert!(matches!(
            quota.reserve_external_worker(1, 1),
            Err(RejectReason::WorkerLimit)
        ));
        let filler = quota
            .reserve_external_storage(
                PROCESS_WORKER_BYTES - quota.snapshot().worker_bytes - 127 * MIB,
            )
            .unwrap();
        assert!(matches!(
            quota.reserve_external_storage(128 * MIB),
            Err(RejectReason::WorkerBytes)
        ));
        drop((
            bank,
            parser,
            clipboard,
            media,
            presenter,
            presentation,
            animation,
            animation_frames,
            icons,
            voice,
            voice_custody,
            video,
            video_storage,
            gpu_probe,
            spectrum,
            supervisor,
            logger,
            logger_storage,
            input,
            input_storage,
            opener,
            runtime,
            filler,
        ));
        assert_eq!(quota.snapshot().worker_threads, 0);
        assert_eq!(quota.snapshot().worker_bytes, 0);
    }

    #[test]
    fn two_interactive_clients_share_one_bank_and_distinct_codec_groups() {
        let bank_owner = test_bank();
        let bank = bank_owner.lock().unwrap_or_else(|error| error.into_inner());
        let execution = &bank.0;
        let root = process_quota();
        let general = general_admission_group().expect("general identity");
        let decoder = codec_admission_group(CodecDirection::Decoder).expect("decoder identity");
        let encoder = codec_admission_group(CodecDirection::Encoder).expect("encoder identity");
        let before_threads = root.snapshot().worker_threads;
        let before_clients = root.snapshot().clients;
        let before_decoder_jobs = decoder.usage().jobs;
        let before_encoder_jobs = encoder.usage().jobs;
        let outbound_limits = ClientLimits {
            jobs: 60,
            service_jobs: 0,
            input_bytes: 64 * 1024,
            result_bytes: 64 * 1024,
        };
        let first_outbound = execution.client(outbound_limits).expect("first outbound");
        let second_outbound = execution.client(outbound_limits).expect("second outbound");
        let first = execution
            .ipc_preparation(first_outbound.clone())
            .expect("first interactive connection");
        let second = execution
            .ipc_preparation(second_outbound.clone())
            .expect("second interactive connection");
        assert_eq!(
            root.snapshot().worker_threads,
            before_threads,
            "interactive codecs reuse the existing CPU bank"
        );
        assert_eq!(root.snapshot().clients, before_clients + 6);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // Fill the declared general result allowance without allocating a
        // payload. Both codec directions must still admit their full envelope.
        let general_credit = execution
            .general
            .try_reserve(
                ilium_execution::Lane::Cpu,
                JobCost {
                    input_bytes: 0,
                    result_bytes: GENERAL_RESULT_BYTES,
                },
            )
            .expect("general capacity stays available");
        let decoder_credit = runtime
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(5), first.reserve_decoder()).await
            })
            .expect("general pressure must not starve decoding")
            .expect("first connection uses the shared decoder identity");
        let encoder_credit = runtime
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(5), second.reserve_encoder()).await
            })
            .expect("general pressure must not starve encoding")
            .expect("second connection uses the distinct encoder identity");
        assert_eq!(decoder.usage().jobs, before_decoder_jobs + 1);
        assert_eq!(encoder.usage().jobs, before_encoder_jobs + 1);
        drop((general_credit, decoder_credit, encoder_credit));
        assert_eq!(decoder.usage().jobs, before_decoder_jobs);
        assert_eq!(encoder.usage().jobs, before_encoder_jobs);

        let before_jobs = general.usage().jobs;
        assert_eq!(before_jobs, 0, "isolated identity test starts without jobs");
        let cost = ilium_execution::JobCost {
            input_bytes: std::mem::size_of::<ilium_execution::ExternalReservation>(),
            result_bytes: 0,
        };
        let mut reservations = Vec::with_capacity(60);
        for _ in 0..30 {
            reservations.push(
                first_outbound
                    .try_reserve_external(cost)
                    .expect("first connection reserves within its child limit"),
            );
        }
        for _ in 0..30 {
            reservations.push(
                second_outbound
                    .try_reserve_external(cost)
                    .expect("second connection shares the aggregate allowance"),
            );
        }
        assert_eq!(general.usage().jobs, before_jobs + 60);
        assert_eq!(first_outbound.usage().jobs, 30);
        assert_eq!(second_outbound.usage().jobs, 30);
        assert!(
            matches!(
                second_outbound.try_reserve_external(cost),
                Err(ilium_execution::RejectReason::JobLimit)
            ),
            "the shared general-client job ceiling still applies across connections"
        );
        drop(reservations);
        assert_eq!(general.usage().jobs, before_jobs);
        drop((first, second));
        drop((first_outbound, second_outbound));
        assert_eq!(root.snapshot().clients, before_clients);
        assert_eq!(decoder.usage().jobs, before_decoder_jobs);
        assert_eq!(encoder.usage().jobs, before_encoder_jobs);
    }
}

#[cfg(test)]
#[path = "execution_startup_tests.rs"]
mod execution_startup_tests;
