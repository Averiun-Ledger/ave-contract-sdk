//! Unit tests for the wasmtime runtime (limits, engine, host memory).
//!
//! The file itself is only compiled under `cfg(all(test, feature = "runtime"))`
//! (see the parent module), so no extra gating is needed here.

use crate::runtime::host::MemoryManager;
use crate::runtime::{
    ContractError, ContractRuntime, InvalidModuleKind, ResolvedMachineSpec, RuntimeError,
    WasmLimits,
};
use ave_common::ValueWrapper;

#[test]
fn wasm_limits_build_clamps_values() {
    let limits = WasmLimits::build(4096, 4);
    assert_eq!(limits.memory_size, 32 * 1024 * 1024);
    assert_eq!(limits.max_table_elements, 1024);
}

#[test]
fn contract_runtime_creates_engine() {
    let runtime = ContractRuntime::new(Some(ResolvedMachineSpec {
        ram_mb: 4096,
        cpu_cores: 2,
    }));
    assert!(runtime.is_ok());
}

#[test]
fn wasm_limits_build_uses_lower_clamp() {
    let limits = WasmLimits::build(256, 1);
    assert_eq!(limits.memory_size, 4 * 1024 * 1024);
    assert_eq!(limits.max_total_memory, 3 * 1024 * 1024);
    assert_eq!(limits.max_table_elements, 512);
}

#[test]
fn wasm_limits_default_matches_expected() {
    let default = WasmLimits::default();
    let built = WasmLimits::build(4096, 2);
    assert_eq!(default.memory_size, built.memory_size);
    assert_eq!(default.max_table_elements, 512);
}

#[test]
fn memory_manager_alloc_and_read_write_round_trip() {
    let mut manager = MemoryManager::default();
    let ptr = manager.alloc(4).unwrap();
    manager.write_bytes(ptr, &[1, 2, 3, 4]).unwrap();
    assert_eq!(manager.read_data(ptr).unwrap(), &[1, 2, 3, 4]);
    assert_eq!(manager.read_bytes(ptr, 4).unwrap(), &[1, 2, 3, 4]);
}

#[test]
fn memory_manager_alloc_too_large_fails() {
    let limits = WasmLimits::build(512, 2);
    let mut manager = MemoryManager::from_limits(&limits);
    let err = manager.alloc(2 * 1024 * 1024).unwrap_err();
    assert!(matches!(err, ContractError::AllocationTooLarge { .. }));
}

#[test]
fn memory_manager_write_out_of_bounds_fails() {
    let mut manager = MemoryManager::default();
    let ptr = manager.alloc(2).unwrap();
    let err = manager.write_bytes(ptr, &[1, 2, 3, 4]).unwrap_err();
    assert!(matches!(
        err,
        ContractError::WriteOutOfBounds { offset: 4, size: 2 }
    ));
}

#[test]
fn memory_manager_invalid_pointer_fails() {
    let manager = MemoryManager::default();
    let err = manager.read_data(9999).unwrap_err();
    assert!(matches!(
        err,
        ContractError::InvalidPointer { pointer: 9999 }
    ));
}

#[test]
fn contract_runtime_with_metrics_and_accessors() {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let runtime = ContractRuntime::with_metrics(None, None).unwrap();
    assert_eq!(
        runtime.limits().memory_size,
        WasmLimits::default().memory_size
    );
    assert_eq!(runtime.limits().max_table_elements, 512);

    let mut runtime_hash = DefaultHasher::new();
    runtime
        .engine()
        .precompile_compatibility_hash()
        .hash(&mut runtime_hash);
    let mut default_hash = DefaultHasher::new();
    wasmtime::Engine::default()
        .precompile_compatibility_hash()
        .hash(&mut default_hash);
    assert_ne!(runtime_hash.finish(), default_hash.finish());
}

#[test]
fn runtime_error_display_and_invalid_module_kind() {
    let err = RuntimeError::InvalidModule(InvalidModuleKind::MissingImports {
        missing: vec!["alloc".to_string()],
    });
    assert!(
        err.to_string()
            .contains("module is missing SDK imports: alloc")
    );
}

#[test]
fn invalid_module_kind_display_wrong_module_and_signature() {
    let err = RuntimeError::InvalidModule(InvalidModuleKind::UnexpectedImportModule {
        module: "evil".to_string(),
        name: "alloc".to_string(),
    });
    assert_eq!(
        err.to_string(),
        "invalid module: module imports 'alloc' from 'evil', expected module 'env'"
    );

    let err = RuntimeError::InvalidModule(InvalidModuleKind::InvalidImportSignature {
        name: "alloc".to_string(),
        expected: "(param i32) (result i32)".to_string(),
    });
    assert_eq!(
        err.to_string(),
        "invalid module: module imports 'alloc' with an invalid signature, expected (param i32) (result i32)"
    );

    let err = RuntimeError::InvalidModule(InvalidModuleKind::UnknownImportFunction {
        name: "hack".to_string(),
    });
    assert!(err.to_string().contains("'hack'"));

    let err = RuntimeError::InvalidModule(InvalidModuleKind::NonFunctionImport {
        import_type: "memory".to_string(),
    });
    assert!(err.to_string().contains("memory"));
}

#[test]
fn declared_min_memory_parses_memory_section() {
    use crate::runtime::config::{WASM_PAGE_BYTES, declared_min_memory_bytes};
    // (module (memory 600)): magic, version, section 5, len 4,
    // count 1, flags 0, min 600 pages (0xD8 0x04 uleb).
    let wasm = vec![
        0x00, 0x61, 0x73, 0x6D, 0x01, 0x00, 0x00, 0x00, 0x05, 0x04, 0x01, 0x00, 0xD8, 0x04,
    ];
    assert_eq!(
        declared_min_memory_bytes(&wasm),
        Some(600 * WASM_PAGE_BYTES)
    );
    // No memory section: zero pages, not an error.
    let bare = vec![0x00, 0x61, 0x73, 0x6D, 0x01, 0x00, 0x00, 0x00];
    assert_eq!(declared_min_memory_bytes(&bare), Some(0));
    // Truncated section: unparseable (never a silent zero — the
    // precompiler rejects it downstream all the same).
    let cut = vec![
        0x00, 0x61, 0x73, 0x6D, 0x01, 0x00, 0x00, 0x00, 0x05, 0x04, 0x01,
    ];
    assert_eq!(declared_min_memory_bytes(&cut), None);
}

#[test]
fn compile_rejects_oversized_minimum_memory() {
    use crate::runtime::config::MIN_FLEET_MEMORY_BYTES;
    // 600 pages (~39 MiB) exceed the 4 MiB instantiable on the smallest
    // node: deterministic fleet-wide, so compile refuses with a verdict
    // instead of anchoring bytes that split the fleet by capacity.
    let wasm = wat::parse_str("(module (memory 600))").unwrap();
    let runtime = ContractRuntime::new(None).unwrap();
    match runtime.compile(&wasm) {
        Err(RuntimeError::InvalidModule(InvalidModuleKind::ExcessiveMemory {
            min_bytes,
            max_bytes,
        })) => {
            assert_eq!(min_bytes, 600 * 65_536);
            assert_eq!(max_bytes, MIN_FLEET_MEMORY_BYTES);
        }
        other => panic!("expected ExcessiveMemory, got {:?}", other.is_ok()),
    }
    // A sane minimum still compiles.
    let ok = wat::parse_str("(module (memory 1))").unwrap();
    assert!(runtime.compile(&ok).is_ok());
    // Exactly at the fleet floor (64 pages = 4 MiB) still compiles;
    // one page over refuses.
    let edge = wat::parse_str("(module (memory 64))").unwrap();
    assert!(runtime.compile(&edge).is_ok());
    let over = wat::parse_str("(module (memory 65))").unwrap();
    assert!(matches!(
        runtime.compile(&over),
        Err(RuntimeError::InvalidModule(
            InvalidModuleKind::ExcessiveMemory { .. }
        ))
    ));
}

#[test]
fn checked_guest_len_accepts_zero_and_normal_values() {
    use crate::runtime::host::checked_guest_len;
    assert_eq!(checked_guest_len(0, 1024).unwrap(), 0);
    assert_eq!(checked_guest_len(1024, 1024).unwrap(), 1024);
}

#[test]
fn checked_guest_len_rejects_negative() {
    use crate::runtime::host::checked_guest_len;
    let err = checked_guest_len(-1, 1024).unwrap_err();
    assert!(matches!(err, ContractError::InvalidLength { len: -1 }));
    assert_eq!(err.to_string(), "invalid length: -1");
}

#[test]
fn checked_guest_len_rejects_above_cap() {
    use crate::runtime::host::checked_guest_len;
    let err = checked_guest_len(2048, 1024).unwrap_err();
    assert!(matches!(
        err,
        ContractError::AllocationTooLarge {
            size: 2048,
            max: 1024
        }
    ));
}

#[test]
fn memory_manager_read_data_at_boundary() {
    // Writing exactly the allocated size and reading back stays in bounds.
    let mut manager = MemoryManager::default();
    let ptr = manager.alloc(8).unwrap();
    manager.write_bytes(ptr, &[9u8; 8]).unwrap();
    assert_eq!(manager.read_data(ptr).unwrap(), &[9u8; 8]);
    // Unknown pointers near usize::MAX must error, never wrap.
    let err = manager.read_data(usize::MAX).unwrap_err();
    assert!(matches!(err, ContractError::InvalidPointer { .. }));
}

#[test]
fn contract_metrics_observe_and_register() {
    use std::time::Duration;

    use crate::runtime::metrics::ContractMetrics;

    let metrics = ContractMetrics::default();
    metrics.observe_contract_execution("success", Duration::from_millis(1));
    metrics.observe_contract_fuel_consumed("success", 1_000);
    metrics.observe_contract_memory_peak("success", 4_096);
    metrics.observe_contract_fuel_exhausted();

    let mut registry = prometheus_client::registry::Registry::default();
    metrics.register_into(&mut registry);
}

#[test]
fn memory_manager_write_bytes_at_respects_allocation_bounds() {
    let mut manager = MemoryManager::default();
    let ptr = manager.alloc(8).unwrap();
    manager.write_bytes_at(ptr, 0, &[1, 2, 3, 4]).unwrap();
    manager.write_bytes_at(ptr, 4, &[5, 6, 7, 8]).unwrap();
    assert_eq!(manager.read_data(ptr).unwrap(), &[1, 2, 3, 4, 5, 6, 7, 8]);
    // Past the end of the allocation: rejected, never wrapped.
    let err = manager.write_bytes_at(ptr, 7, &[9, 10]).unwrap_err();
    assert!(matches!(err, ContractError::WriteOutOfBounds { .. }));
    // Unknown base pointer: rejected.
    let err = manager.write_bytes_at(9999, 0, &[1]).unwrap_err();
    assert!(matches!(err, ContractError::InvalidPointer { .. }));
}

#[test]
fn write_contract_data_matches_borsh_encoding() {
    use ave_common::ContractData;
    use borsh::to_vec as borsh_to_vec;

    use crate::runtime::contract_runtime::write_contract_data;

    for payload in [&b""[..], b"{}", b"{\"a\":[1,2,3]}", &vec![7u8; 1000]] {
        let data = ContractData(payload.to_vec());
        let mut manager = MemoryManager::default();
        let ptr = write_contract_data(&mut manager, &data).unwrap();
        assert_eq!(
            manager.read_data(ptr as usize).unwrap(),
            borsh_to_vec(&data).unwrap().as_slice(),
            "staged bytes must be byte-identical to borsh"
        );
    }
}

#[test]
fn epoch_deadline_interrupts_wall_clock_loop() {
    use std::time::Duration;

    // Each iteration copies 1 MiB through a host call: milliseconds of
    // wall time for negligible fuel, so the deadline (not fuel) fires.
    // A pure-wasm spin would race fuel exhaustion instead.
    let wat = r#"(module
        (import "env" "pointer_len" (func (param i32) (result i32)))
        (import "env" "alloc" (func (param i32) (result i32)))
        (import "env" "read_bytes" (func (param i32 i32 i32)))
        (import "env" "write_bytes" (func (param i32 i32 i32)))
        (memory (export "memory") 64)
        (func (export "main_function") (param i32 i32 i32 i32) (result i32)
            (local $buf i32)
            (local.set $buf (call 1 (i32.const 1048576)))
            (loop $again
                (call 3 (local.get $buf) (local.get $buf) (i32.const 1048576))
                (br $again))
            i32.const 0)
    )"#;
    let wasm = wat::parse_str(wat).unwrap();
    let runtime = ContractRuntime::new(None).unwrap();
    let (module, _) = runtime.compile(&wasm).unwrap();
    let null = ValueWrapper(serde_json::Value::Null);
    let err = match runtime.execute_with_deadline(
        &module,
        &null,
        &null,
        &null,
        false,
        Duration::from_millis(300),
    ) {
        Ok(_) => panic!("loop should not finish within the deadline"),
        Err(e) => e,
    };
    assert!(
        matches!(err, RuntimeError::DeadlineExceeded),
        "expected DeadlineExceeded, got {err:?}"
    );
}
