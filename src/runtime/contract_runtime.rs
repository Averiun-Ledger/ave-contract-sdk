//! wasmtime-backed runtime that compiles, validates, and executes contract modules.

use std::{
    collections::HashSet,
    hash::{DefaultHasher, Hash, Hasher},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use ave_common::{
    ContractData, ContractInitCheckData, ContractResultData, ValueWrapper,
    identity::{DigestIdentifier, HashAlgorithm, hash_borsh},
};
use borsh::BorshDeserialize;
use wasmtime::{ExternType, FuncType, Linker, Module, Store, Trap, UpdateDeadline, ValType};

use crate::runtime::{
    InvalidModuleKind, ResolvedMachineSpec, RuntimeError, WasmLimits,
    config::{
        EPOCH_TICK, MAX_FUEL, MAX_FUEL_COMPILATION, MIN_FLEET_MEMORY_BYTES,
        NO_EPOCH_DEADLINE_TICKS, create_secure_wasmtime_config, declared_min_memory_bytes,
    },
    executor::{ExecutionResult, ExecutionStats},
    host::{MemoryManager, generate_linker},
    metrics::ContractMetrics,
};

const SDK_FUNCTIONS: &[&str] = &["pointer_len", "alloc", "read_bytes", "write_bytes"];

/// A precompiled contract module ready for validation and execution.
/// Holds only the deserialized module: the serialized bytes live on
/// disk after persisting and are never needed resident (regenerable
/// via `Module::serialize` if a use ever appears).
pub struct CompiledModule {
    module: Arc<Module>,
}

impl CompiledModule {
    pub(crate) fn inner(&self) -> &Module {
        &self.module
    }
}

/// A configured contract runtime with its engine, limits, and optional metrics.
pub struct ContractRuntime {
    engine: wasmtime::Engine,
    limits: WasmLimits,
    linker: Linker<MemoryManager>,
    metrics: Option<Arc<ContractMetrics>>,
    /// Stops the epoch ticker thread on drop. Shared so cloned handles
    /// (if any) keep the same lifetime as the original runtime.
    epoch_shutdown: Arc<AtomicBool>,
}

impl Drop for ContractRuntime {
    fn drop(&mut self) {
        self.epoch_shutdown.store(true, Ordering::Relaxed);
    }
}

impl ContractRuntime {
    /// Creates a runtime, deriving limits from `spec` or the defaults when `spec` is `None`.
    pub fn new(spec: Option<ResolvedMachineSpec>) -> Result<Self, RuntimeError> {
        let limits = spec.map_or_else(WasmLimits::default, |s| {
            WasmLimits::build(s.ram_mb, s.cpu_cores)
        });
        let engine = wasmtime::Engine::new(&create_secure_wasmtime_config(&limits))
            .map_err(|e| RuntimeError::EngineCreation(format!("{e:#}")))?;
        let linker = generate_linker(&engine)
            .map_err(|e| RuntimeError::EngineCreation(format!("linker setup failed: {e}")))?;
        // Single shared epoch clock for every execution on this engine:
        // absolute per-execution deadlines on one monotonic timeline can
        // neither fire early nor starve each other however many executions
        // run concurrently. The thread exits when the runtime is dropped.
        let epoch_shutdown = Arc::new(AtomicBool::new(false));
        {
            let engine = engine.clone();
            let shutdown = Arc::clone(&epoch_shutdown);
            std::thread::Builder::new()
                .name("wasmtime-epoch-tick".to_owned())
                .spawn(move || {
                    while !shutdown.load(Ordering::Relaxed) {
                        std::thread::sleep(EPOCH_TICK);
                        engine.increment_epoch();
                    }
                })
                .map_err(|e| {
                    RuntimeError::EngineCreation(format!("epoch ticker spawn failed: {e}"))
                })?;
        }
        Ok(Self {
            engine,
            limits,
            linker,
            metrics: None,
            epoch_shutdown,
        })
    }

    /// Creates a runtime like `new` and attaches the given Prometheus `metrics`.
    pub fn with_metrics(
        spec: Option<ResolvedMachineSpec>,
        metrics: Option<Arc<ContractMetrics>>,
    ) -> Result<Self, RuntimeError> {
        let mut runtime = Self::new(spec)?;
        runtime.metrics = metrics;
        Ok(runtime)
    }

    /// Returns the underlying wasmtime engine.
    pub fn engine(&self) -> &wasmtime::Engine {
        &self.engine
    }

    /// Returns the limits this runtime was built with.
    pub fn limits(&self) -> &WasmLimits {
        &self.limits
    }

    /// Precompiles `wasm_bytes` and deserializes them into a `CompiledModule`.
    /// Returns the module together with its serialized bytes (for the
    /// caller to persist); the module itself retains no copy.
    ///
    /// # Safety
    ///
    /// The precompiled bytes are produced by this engine's own `precompile_module` and
    /// immediately deserialized with the same engine, so they are guaranteed compatible
    /// with `self.engine`.
    pub fn compile(&self, wasm_bytes: &[u8]) -> Result<(CompiledModule, Vec<u8>), RuntimeError> {
        // Fail fast on modules the smallest compliant node could never
        // instantiate: deterministic fleet-wide, so compilers reject
        // them with a verdict instead of anchoring bytes that split
        // the fleet between nodes with and without capacity.
        if let Some(min_bytes) = declared_min_memory_bytes(wasm_bytes)
            && min_bytes > MIN_FLEET_MEMORY_BYTES as u64
        {
            return Err(RuntimeError::InvalidModule(
                InvalidModuleKind::ExcessiveMemory {
                    min_bytes,
                    max_bytes: MIN_FLEET_MEMORY_BYTES,
                },
            ));
        }
        let precompiled_bytes = self
            .engine
            .precompile_module(wasm_bytes)
            .map_err(|e| RuntimeError::PrecompileFailed(format!("{e:#}")))?;

        let module = unsafe {
            Module::deserialize(&self.engine, &precompiled_bytes)
                .map_err(|e| RuntimeError::DeserializationFailed(format!("{e:#}")))?
        };

        Ok((
            CompiledModule {
                module: Arc::new(module),
            },
            precompiled_bytes,
        ))
    }

    /// Loads a module from caller-supplied precompiled bytes. No copy
    /// of the bytes is retained.
    ///
    /// # Safety
    ///
    /// `precompiled_bytes` must have been produced by `Engine::precompile_module` on an
    /// engine compatible with this one (same wasmtime version and configuration).
    /// Deserializing bytes from any other source is undefined behavior in wasmtime.
    pub fn load_precompiled(
        &self,
        precompiled_bytes: &[u8],
    ) -> Result<CompiledModule, RuntimeError> {
        let module = unsafe {
            Module::deserialize(&self.engine, precompiled_bytes)
                .map_err(|e| RuntimeError::DeserializationFailed(format!("{e:#}")))?
        };

        Ok(CompiledModule {
            module: Arc::new(module),
        })
    }

    /// Validates that `module` imports exactly the SDK functions, exposes `main_function`
    /// and `init_check_function`, and accepts `initial_state`.
    ///
    /// # Effects
    ///
    /// This is not a pure inspection: it instantiates the module and
    /// executes `init_check_function` under `MAX_FUEL_COMPILATION`.
    /// Callers must treat it as untrusted-code execution (fuel-metered
    /// and memory-limited, but execution nonetheless).
    pub fn validate(
        &self,
        module: &CompiledModule,
        initial_state: &ValueWrapper,
    ) -> Result<(), RuntimeError> {
        self.validate_inner(module, initial_state)
    }

    fn validate_inner(
        &self,
        module: &CompiledModule,
        initial_state: &ValueWrapper,
    ) -> Result<(), RuntimeError> {
        let imports = module.inner().imports();
        let mut pending_sdk: HashSet<&str> = SDK_FUNCTIONS.iter().copied().collect();

        for import in imports {
            if import.module() != "env" {
                return Err(RuntimeError::InvalidModule(
                    InvalidModuleKind::UnexpectedImportModule {
                        module: import.module().to_string(),
                        name: import.name().to_string(),
                    },
                ));
            }
            match import.ty() {
                ExternType::Func(func_ty) => {
                    if let Some(expected) = expected_sdk_signature(import.name())
                        && !signature_matches(&func_ty, expected)
                    {
                        return Err(RuntimeError::InvalidModule(
                            InvalidModuleKind::InvalidImportSignature {
                                name: import.name().to_string(),
                                expected: expected.2.to_string(),
                            },
                        ));
                    }
                    if !pending_sdk.remove(import.name()) {
                        return Err(RuntimeError::InvalidModule(
                            InvalidModuleKind::UnknownImportFunction {
                                name: import.name().to_string(),
                            },
                        ));
                    }
                }
                extern_type => {
                    return Err(RuntimeError::InvalidModule(
                        InvalidModuleKind::NonFunctionImport {
                            import_type: format!("{:?}", extern_type),
                        },
                    ));
                }
            }
        }

        if !pending_sdk.is_empty() {
            return Err(RuntimeError::InvalidModule(
                InvalidModuleKind::MissingImports {
                    missing: pending_sdk.into_iter().map(|s| s.to_string()).collect(),
                },
            ));
        }

        let (context, state_ptr) = generate_context(initial_state, &self.limits)?;
        let mut store = Store::new(&self.engine, context);
        store.limiter(|data| &mut data.store_limits);
        // Build-time validation has no wall-clock deadline (bounded by
        // fuel and the cargo build timeout): opt out explicitly, as
        // epoch-instrumented code traps immediately on the default.
        store.set_epoch_deadline(NO_EPOCH_DEADLINE_TICKS);
        store
            .set_fuel(MAX_FUEL_COMPILATION)
            .map_err(|e| RuntimeError::FuelLimitError(format!("{e:#}")))?;

        let instance = self
            .linker
            .instantiate(&mut store, module.inner())
            .map_err(|e| RuntimeError::InstantiationFailed(format!("{e:#}")))?;

        let _ = instance
            .get_typed_func::<(u32, u32, u32, u32), u32>(&mut store, "main_function")
            .map_err(|_| RuntimeError::EntryPointNotFound {
                function: "main_function",
            })?;

        let init_contract_entrypoint = instance
            .get_typed_func::<u32, u32>(&mut store, "init_check_function")
            .map_err(|_| RuntimeError::EntryPointNotFound {
                function: "init_check_function",
            })?;

        let result_ptr = init_contract_entrypoint
            .call(&mut store, state_ptr)
            .map_err(|e| RuntimeError::ContractExecutionFailed(format!("{e:#}")))?;

        check_init_result(&store, result_ptr)?;
        Ok(())
    }

    /// Executes `module`'s `main_function` with the given state, initial state, event, and
    /// ownership flag under fuel and memory limits.
    ///
    /// Returns the execution result together with resource-usage statistics, and records
    /// execution metrics when enabled.
    pub fn execute(
        &self,
        module: &CompiledModule,
        state: &ValueWrapper,
        init_state: &ValueWrapper,
        event: &ValueWrapper,
        is_owner: bool,
    ) -> Result<(ExecutionResult, ExecutionStats), RuntimeError> {
        let started_at = Instant::now();
        // No wall-clock deadline: only for harnesses and off-chain tools.
        // Production always uses `execute_with_deadline`.
        let result = self.execute_inner(
            module,
            state,
            init_state,
            event,
            is_owner,
            NO_EPOCH_DEADLINE_TICKS,
        );

        if let Some(metrics) = &self.metrics {
            // Business outcome, not host outcome: a contract that
            // rejects (`success: false`) executed fine — counting it
            // as "success" lies in dashboards. Only traps and host
            // failures are "error".
            let result_label = match &result {
                Ok((execution, _)) if execution.success => "accepted",
                Ok(_) => "rejected",
                Err(_) => "error",
            };
            metrics.observe_contract_execution(result_label, started_at.elapsed());
        }

        result
    }

    /// Executes like [`execute`](Self::execute) but interrupts the guest
    /// once `deadline` elapses, returning
    /// [`RuntimeError::DeadlineExceeded`] instead of hanging a worker.
    /// The deadline is wall-clock, never a vote: callers must treat it
    /// as an unavailable node, not as a verdict on the contract.
    pub fn execute_with_deadline(
        &self,
        module: &CompiledModule,
        state: &ValueWrapper,
        init_state: &ValueWrapper,
        event: &ValueWrapper,
        is_owner: bool,
        deadline: Duration,
    ) -> Result<(ExecutionResult, ExecutionStats), RuntimeError> {
        let ticks = deadline.as_millis().div_ceil(EPOCH_TICK.as_millis()).max(1);
        let ticks = u64::try_from(ticks).unwrap_or(NO_EPOCH_DEADLINE_TICKS);
        let started_at = Instant::now();
        let result = self.execute_inner(module, state, init_state, event, is_owner, ticks);

        if let Some(metrics) = &self.metrics {
            let result_label = match &result {
                Ok((execution, _)) if execution.success => "accepted",
                Ok(_) => "rejected",
                Err(_) => "error",
            };
            metrics.observe_contract_execution(result_label, started_at.elapsed());
        }

        result
    }

    fn execute_inner(
        &self,
        module: &CompiledModule,
        state: &ValueWrapper,
        init_state: &ValueWrapper,
        event: &ValueWrapper,
        is_owner: bool,
        epoch_deadline_ticks: u64,
    ) -> Result<(ExecutionResult, ExecutionStats), RuntimeError> {
        let (context, state_ptr, init_state_ptr, event_ptr) =
            generate_execution_context(state, init_state, event, &self.limits)?;

        let mut store = Store::new(&self.engine, context);
        store.limiter(|data| &mut data.store_limits);
        store
            .set_fuel(MAX_FUEL)
            .map_err(|e| RuntimeError::FuelLimitError(format!("{e:#}")))?;
        // Every store needs an explicit deadline once epoch interruption
        // is enabled, or the guest traps immediately (deadline 0).
        store.set_epoch_deadline(epoch_deadline_ticks);
        store.epoch_deadline_callback(|mut ctx| {
            // Flag, not error matching: the trap surfaces wrapped and the
            // flag tells it apart from any other failure deterministically.
            ctx.data_mut().deadline_fired = true;
            Err::<UpdateDeadline, _>(wasmtime::Error::msg("epoch deadline exceeded"))
        });

        let instance = self
            .linker
            .instantiate(&mut store, module.inner())
            .map_err(|e| RuntimeError::InstantiationFailed(format!("{e:#}")))?;

        let contract_entrypoint = instance
            .get_typed_func::<(u32, u32, u32, u32), u32>(&mut store, "main_function")
            .map_err(|_| RuntimeError::EntryPointNotFound {
                function: "main_function",
            })?;

        let call_result = contract_entrypoint.call(
            &mut store,
            (
                state_ptr,
                init_state_ptr,
                event_ptr,
                if is_owner { 1 } else { 0 },
            ),
        );

        let remaining = store.get_fuel().unwrap_or(0);
        let fuel_consumed = MAX_FUEL.saturating_sub(remaining);
        let memory_bytes = instance
            .get_memory(&mut store, "memory")
            .map(|m| m.size(&store) * 64 * 1024)
            .unwrap_or(0);

        let fuel_exhausted = matches!(
            call_result
                .as_ref()
                .err()
                .and_then(|e| e.downcast_ref::<Trap>()),
            Some(&Trap::OutOfFuel)
        );

        if let Some(metrics) = &self.metrics {
            let result_label = if call_result.is_ok() {
                "success"
            } else {
                "error"
            };
            metrics.observe_contract_fuel_consumed(result_label, fuel_consumed);
            metrics.observe_contract_memory_peak(result_label, memory_bytes);
            if fuel_exhausted {
                metrics.observe_contract_fuel_exhausted();
            }
        }

        match call_result {
            Ok(result_ptr) => {
                let result = get_execution_result(&store, result_ptr)?;
                Ok((
                    result,
                    ExecutionStats {
                        fuel_consumed,
                        memory_bytes: usize::try_from(memory_bytes).unwrap_or(usize::MAX),
                        fuel_exhausted: false,
                    },
                ))
            }
            Err(e) => {
                // Wall-clock deadline first: a slow machine must step down
                // (unavailable), never vote against the contract. Checked
                // via flag because the trap surfaces wrapped.
                if store.data().deadline_fired {
                    return Err(RuntimeError::DeadlineExceeded);
                }
                // Typed out-of-fuel: deterministic (same fuel budget
                // everywhere), so callers can return a verdict instead
                // of treating it like a broken node. The stats would
                // otherwise be lost with the early return.
                if fuel_exhausted {
                    Err(RuntimeError::OutOfFuel {
                        consumed: fuel_consumed,
                    })
                } else {
                    Err(RuntimeError::ContractExecutionFailed(format!("{e:#}")))
                }
            }
        }
    }

    /// Hashes the engine's precompile-compatibility value into a `DigestIdentifier` using `hash`.
    pub fn engine_fingerprint(
        &self,
        hash: HashAlgorithm,
    ) -> Result<DigestIdentifier, RuntimeError> {
        let mut hasher = DefaultHasher::new();
        self.engine
            .precompile_compatibility_hash()
            .hash(&mut hasher);
        hash_borsh(&*hash.hasher(), &hasher.finish()).map_err(|e| {
            RuntimeError::SerializationError {
                context: "engine fingerprint".to_owned(),
                details: e.to_string(),
            }
        })
    }
}

/// Expected WASM-level signature of each SDK host function.
///
/// Compares at `ValKind` level, where `i32`/`u32` are the same type, so the
/// host closures (typed with `u32`) and the guest declarations (typed with
/// `i32`) both match.
fn expected_sdk_signature(
    name: &str,
) -> Option<(&'static [ValType], &'static [ValType], &'static str)> {
    use ValType::I32;
    match name {
        "pointer_len" | "alloc" => Some((&[I32], &[I32], "(param i32) (result i32)")),
        "read_bytes" | "write_bytes" => Some((&[I32, I32, I32], &[], "(param i32 i32 i32)")),
        _ => None,
    }
}

fn valtype_eq(a: &ValType, b: &ValType) -> bool {
    use ValType::*;
    matches!(
        (a, b),
        (I32, I32) | (I64, I64) | (F32, F32) | (F64, F64) | (V128, V128)
    ) || matches!((a, b), (Ref(_), Ref(_)))
}

fn valtypes_eq(a: impl ExactSizeIterator<Item = ValType>, b: &[ValType]) -> bool {
    a.len() == b.len() && a.zip(b.iter()).all(|(x, y)| valtype_eq(&x, y))
}

fn signature_matches(actual: &FuncType, expected: (&[ValType], &[ValType], &str)) -> bool {
    valtypes_eq(actual.params(), expected.0) && valtypes_eq(actual.results(), expected.1)
}

fn value_to_contract_data(value: &ValueWrapper) -> Result<ContractData, RuntimeError> {
    serde_json::to_vec(&value.0)
        .map(ContractData)
        .map_err(|e| RuntimeError::SerializationError {
            context: "value to contract data".to_owned(),
            details: e.to_string(),
        })
}

/// Writes `ContractData` into guest staging memory with its borsh
/// framing but without an intermediate buffer: `ContractData` is a
/// `Vec<u8>` newtype, so its encoding is exactly a `u32` LE length
/// followed by the raw bytes. Saves one allocation and one full
/// memcpy per contract argument.
pub(crate) fn write_contract_data(
    context: &mut MemoryManager,
    data: &ContractData,
) -> Result<u32, RuntimeError> {
    let payload = &data.0;
    let len_u32: u32 = payload
        .len()
        .try_into()
        .map_err(|_| RuntimeError::SerializationError {
            context: "contract data borsh".to_owned(),
            details: format!("{} bytes do not fit the borsh u32 length", payload.len()),
        })?;
    let ptr = context
        .alloc(4 + payload.len())
        .map_err(|e| RuntimeError::MemoryAllocationFailed(e.to_string()))?;
    context
        .write_bytes_at(ptr, 0, &len_u32.to_le_bytes())
        .map_err(|e| RuntimeError::MemoryAllocationFailed(e.to_string()))?;
    context
        .write_bytes_at(ptr, 4, payload)
        .map_err(|e| RuntimeError::MemoryAllocationFailed(e.to_string()))?;
    Ok(ptr as u32)
}

fn generate_context(
    state: &ValueWrapper,
    limits: &WasmLimits,
) -> Result<(MemoryManager, u32), RuntimeError> {
    let mut context = MemoryManager::from_limits(limits);
    let data = value_to_contract_data(state)?;
    let ptr = write_contract_data(&mut context, &data)?;
    Ok((context, ptr))
}

fn generate_execution_context(
    state: &ValueWrapper,
    init_state: &ValueWrapper,
    event: &ValueWrapper,
    limits: &WasmLimits,
) -> Result<(MemoryManager, u32, u32, u32), RuntimeError> {
    let mut context = MemoryManager::from_limits(limits);

    let state_data = value_to_contract_data(state)?;
    let state_ptr = write_contract_data(&mut context, &state_data)?;

    let init_data = value_to_contract_data(init_state)?;
    let init_ptr = write_contract_data(&mut context, &init_data)?;

    let event_data = value_to_contract_data(event)?;
    let event_ptr = write_contract_data(&mut context, &event_data)?;

    Ok((context, state_ptr, init_ptr, event_ptr))
}

fn check_init_result(store: &Store<MemoryManager>, result_ptr: u32) -> Result<(), RuntimeError> {
    let memory = store
        .data()
        .read_data(result_ptr as usize)
        .map_err(|e| RuntimeError::MemoryAllocationFailed(e.to_string()))?;
    let check = ContractInitCheckData::try_from_slice(memory).map_err(|e| {
        RuntimeError::SerializationError {
            context: "init check result".to_owned(),
            details: e.to_string(),
        }
    })?;
    if check.success {
        Ok(())
    } else {
        Err(RuntimeError::ContractExecutionFailed(check.error))
    }
}

fn get_execution_result(
    store: &Store<MemoryManager>,
    result_ptr: u32,
) -> Result<ExecutionResult, RuntimeError> {
    let memory = store
        .data()
        .read_data(result_ptr as usize)
        .map_err(|e| RuntimeError::MemoryAllocationFailed(e.to_string()))?;
    let result = ContractResultData::try_from_slice(memory).map_err(|e| {
        RuntimeError::SerializationError {
            context: "execution result".to_owned(),
            details: e.to_string(),
        }
    })?;
    let final_state = serde_json::from_slice(&result.final_state.0)
        .map(ValueWrapper)
        .map_err(|e| RuntimeError::SerializationError {
            context: "final state json".to_owned(),
            details: e.to_string(),
        })?;
    Ok(ExecutionResult {
        final_state,
        success: result.success,
        error: result.error,
    })
}
