//! Instruction dispatch for the IR VM.
//!
//! Each instruction is executed against the current `Vm` state.
//! Terminators are handled by the caller (`run_loop`) so this
//! module only processes non-terminator instructions.
//!
//! [`execute`] routes by category and each category has a function of
//! its own — the same shape, and the same words, the AOT lane uses in
//! `compiler::codegen::lower_inst`. The two lanes implement one
//! instruction set twice, so an instruction that sits under
//! `exec_strings` here and `lower_strings` there is one lookup in each
//! rather than a search through a six-hundred-line match.
//!
//! The routing match is **exhaustive**: a new `InstKind` fails the
//! build here, where the question "which category" has to be
//! answered. The `unreachable!` at the end of each category is the
//! other half of that — it can only fire if the router sends an
//! instruction to the wrong function.
//!
//! Everything the interpreter used to reach for here — stdout, the
//! heap manager, the allocator stack, the allocation counters — now
//! arrives through the `VmHost` (COMPILE-TIME-EVAL C6), so this
//! module has no crate-internal dependencies beyond `compiler_ir`.

use compiler_ir::{BinOp, Const, InstKind, Instruction, LocalId, Type, UnaryOp};
use string_interner::Symbol;

use crate::host::VmHost;
use crate::{RawSlot, Vm};

/// Execute a single non-terminator instruction.
pub fn execute(vm: &mut Vm, inst: &Instruction) {
    // DEBUG-OBS D4: hand the calling instruction's backtrace frame to
    // whichever `call_function` this dispatch reaches. Set here rather
    // than in each of the call arms — they all end in the same place,
    // and one of them forgetting is exactly the kind of hole this
    // phase exists to close.
    vm.set_pending_frame(inst.frame);
    // Routed by category, the way the AOT lane routes
    // `lower_instruction_inner`. The same instruction sits under the
    // same word in both lanes, so adding one means visiting the
    // same-named function in each rather than finding where it fits
    // in a six-hundred-line match.
    match &inst.kind {
        InstKind::Const(..)
        | InstKind::BinOp { .. }
        | InstKind::UnaryOp { .. }
        | InstKind::Cast { .. }
        | InstKind::LoadLocal(..)
        | InstKind::StoreLocal { .. }
        | InstKind::AddressOf { .. }
        | InstKind::LoadRef { .. }
        | InstKind::StoreRef { .. }
        | InstKind::ArrayElemAddr { .. }
        | InstKind::DynCoerceSlotAddr { .. } => exec_values_and_locals(vm, inst),
        InstKind::Call { .. }
        | InstKind::CallStruct { .. }
        | InstKind::CallTuple { .. }
        | InstKind::CallEnum { .. }
        | InstKind::CallWithSelfWriteback { .. }
        | InstKind::CallWithSelfWritebackCompound { .. }
        | InstKind::CallIndirect { .. }
        | InstKind::CallIndirectFn { .. }
        | InstKind::CallIndirectFnStruct { .. }
        | InstKind::CallIndirectFnTuple { .. }
        | InstKind::CallIndirectFnEnum { .. }
        | InstKind::FuncAddr { .. }
        | InstKind::MakeClosure { .. }
        | InstKind::VtableAddr { .. }
        | InstKind::ParFor { .. }
        | InstKind::TaskSpawn { .. }
        | InstKind::Backtrace => exec_calls(vm, inst),
        InstKind::Print { .. }
        | InstKind::PrintStr { .. }
        | InstKind::PrintRaw { .. }
        | InstKind::ConstStr { .. }
        | InstKind::ConstStrBytes { .. }
        | InstKind::ConstBytesAddr { .. } => exec_printing(vm, inst),
        InstKind::ArrayLoad { .. }
        | InstKind::ArrayStore { .. } => exec_arrays(vm, inst),
        InstKind::HeapAlloc { .. }
        | InstKind::HeapRealloc { .. }
        | InstKind::HeapFree { .. }
        | InstKind::HeapCheck { .. }
        | InstKind::HeapPoison { .. }
        | InstKind::HeapCheckFree { .. }
        | InstKind::PtrRead { .. }
        | InstKind::PtrWrite { .. } => exec_heap_and_pointer(vm, inst),
        InstKind::StrLen { .. }
        | InstKind::StrConcat { .. }
        | InstKind::StrEq { .. }
        | InstKind::StrFromBytes { .. }
        | InstKind::ToString { .. }
        | InstKind::Format { .. } => exec_strings(vm, inst),
        InstKind::MemCopy { .. }
        | InstKind::MemMove { .. }
        | InstKind::MemSet { .. }
        | InstKind::MemEq { .. }
        | InstKind::MemFind { .. }
        | InstKind::MemFindSeq { .. }
        | InstKind::AllocPush { .. }
        | InstKind::AllocPop
        | InstKind::AllocCurrent
        | InstKind::PtrIsNull { .. }
        | InstKind::PtrEq { .. }
        | InstKind::MemStat { .. }
        | InstKind::MemStatEnable
        | InstKind::RecordAllocatorLayout { .. } => exec_allocator_and_memory(vm, inst),
        InstKind::SimdSplat { .. }
        | InstKind::SimdLoad { .. }
        | InstKind::SimdStore { .. }
        | InstKind::SimdExtract { .. }
        | InstKind::SimdInsert { .. }
        | InstKind::SimdSelect { .. }
        | InstKind::SimdReduce { .. }
        | InstKind::SimdTest { .. }
        | InstKind::SimdBitmask { .. }
        | InstKind::SimdSwizzle { .. }
        | InstKind::SimdShuffle { .. }
        | InstKind::SimdBitcast { .. } => exec_simd(vm, inst),
    }
}

/// Constants, arithmetic, casts, and the local / reference slots that
/// values move through.
fn exec_values_and_locals(vm: &mut Vm, inst: &Instruction) {
    let host = vm.host();
    match &inst.kind {
        InstKind::Const(c) => {
            let slot = const_to_slot(*c);
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, slot);
            }
        }
        InstKind::BinOp { op, lhs, rhs } => {
            let l = vm.read_value(*lhs);
            let r = vm.read_value(*rhs);
            // Operand type drives f64 / signed / unsigned dispatch. Prefer
            // the recorded lhs type; fall back to the result type (correct
            // for arithmetic, where result type == operand type).
            let ty = vm
                .value_type(*lhs)
                .or_else(|| inst.result.map(|(_, t)| t))
                .unwrap_or(Type::I64);
            // `str` equality compares content, not the handle pointer
            // (each `ConstStr` allocates a fresh str, so identical literals
            // have distinct handles — pointer eq would always be false,
            // matching the tree-walker which compares bytes). Used by
            // `match s { "lit" => .. }` and `==` / `!=` on `str`.
            let result = if let Type::Vector(v) = ty {
                // SIMD: lane-wise, and a comparison yields a mask
                // rather than a `bool`. A shift is the one operator
                // whose right operand is a scalar amount.
                if matches!(*op, BinOp::Shl | BinOp::Shr) {
                    RawSlot::from_v128(crate::simd::shift(
                        *op,
                        l.read_v128(),
                        unsafe { r.u64 },
                        v,
                    ))
                } else {
                    RawSlot::from_v128(crate::simd::binop(*op, l.read_v128(), r.read_v128(), v))
                }
            } else if matches!(ty, Type::Str)
                && matches!(*op, BinOp::Eq | BinOp::Ne)
            {
                let eq = host.read_str(unsafe { l.u64 }) == host.read_str(unsafe { r.u64 });
                RawSlot::from_bool(if matches!(*op, BinOp::Eq) { eq } else { !eq })
            } else {
                eval_binop(*op, l, r, ty)
            };
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, result);
            }
        }
        InstKind::UnaryOp { op, operand } => {
            let v = vm.read_value(*operand);
            let ty = vm
                .value_type(*operand)
                .or_else(|| inst.result.map(|(_, t)| t))
                .unwrap_or(Type::I64);
            let result = match ty {
                // SIMD: lane-wise `-` / `~`.
                Type::Vector(vt) => {
                    RawSlot::from_v128(crate::simd::unaryop(*op, v.read_v128(), vt))
                }
                _ => eval_unaryop(*op, v, ty),
            };
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, result);
            }
        }
        InstKind::LoadLocal(local) => {
            let slot = vm.read_local(*local);
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, slot);
            }
        }
        InstKind::StoreLocal { dst, src } => {
            let slot = vm.read_value(*src);
            vm.write_local(*dst, slot);
        }
        InstKind::Cast { value, from, to } => {
            let v = vm.read_value(*value);
            let result = eval_cast(v, *from, *to);
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, result);
            }
        }
        InstKind::AddressOf { local } => {
            // Phase 3c: pointer to an address-taken local's backing cell.
            let addr = vm.addr_of_local(*local);
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_u64(addr));
            }
        }
        InstKind::LoadRef { ptr, ty } => {
            // Phase 3c: dereference a pointer to read a scalar of `ty`.
            let p = unsafe { vm.read_value(*ptr).u64 };
            let result = host.ptr_read(p, 0, *ty).unwrap_or_default();
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, result);
            }
        }
        InstKind::StoreRef { ptr, value, ty } => {
            // Phase 3c: write a scalar through a pointer.
            let p = unsafe { vm.read_value(*ptr).u64 };
            let v = vm.read_value(*value);
            host.ptr_write(p, 0, v, *ty);
        }
        InstKind::ArrayElemAddr { slot, index, elem_ty: _ } => {
            let idx = vm.read_value(*index);
            let base = vm.current_frame().array_bases[slot.0 as usize];
            let stride = vm.current_frame().array_strides[slot.0 as usize];
            let addr = base + unsafe { idx.u64 } * stride;
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_u64(addr));
            }
        }
        InstKind::DynCoerceSlotAddr { slot_idx } => {
            // Phase 3b: yield the address of a caller-frame coercion buffer
            // for a field-bearing struct passed through `&dyn Trait`.
            let addr = vm.dyn_coerce_addr(*slot_idx);
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_u64(addr));
            }
        }
        _ => unreachable!("exec_values_and_locals was handed an instruction it does not own"),
    }
}

/// Everything that hands control to another function — direct, through
/// a value, or through a vtable — and the instructions that name one.
fn exec_calls(vm: &mut Vm, inst: &Instruction) {
    let host = vm.host();
    match &inst.kind {
        InstKind::Call { target, args } => {
            let arg_slots: Vec<RawSlot> = args.iter().map(|a| vm.read_value(*a)).collect();
            let return_dest = inst.result.map(|(vid, _)| vid);
            vm.call_function(*target, arg_slots, return_dest, Vec::new());
        }
        InstKind::CallStruct { target, args, dests } => {
            let arg_slots: Vec<RawSlot> = args.iter().map(|a| vm.read_value(*a)).collect();
            vm.call_function(*target, arg_slots, None, dests.clone());
        }
        InstKind::CallTuple { target, args, dests } => {
            let arg_slots: Vec<RawSlot> = args.iter().map(|a| vm.read_value(*a)).collect();
            vm.call_function(*target, arg_slots, None, dests.clone());
        }
        InstKind::CallEnum { target, args, dests } => {
            let arg_slots: Vec<RawSlot> = args.iter().map(|a| vm.read_value(*a)).collect();
            vm.call_function(*target, arg_slots, None, dests.clone());
        }
        // DEBUG-OBS D5: the VM has a call stack of its own, so the
        // answer is the same walk the panic path makes.
        InstKind::Backtrace => {
            let text = vm.backtrace_text();
            let addr = host.alloc_str_bytes(text.trim_start_matches('\n').as_bytes());
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_u64(addr));
            }
        }
        InstKind::CallWithSelfWriteback { target, args, ret_dest, self_dests, .. } => {
            // Phase 3c: `&mut self` call. The callee returns
            // `[ret_leaf?, self_writeback_leaves...]`; route every
            // returned leaf into the combined dest list so the existing
            // multi-result return wiring distributes them.
            let arg_slots: Vec<RawSlot> = args.iter().map(|a| vm.read_value(*a)).collect();
            let mut dests: Vec<LocalId> = Vec::with_capacity(self_dests.len() + 1);
            if let Some(local) = ret_dest {
                dests.push(*local);
            }
            dests.extend_from_slice(self_dests);
            vm.call_function(*target, arg_slots, None, dests);
        }
        InstKind::CallWithSelfWritebackCompound { target, args, ret_dests, self_dests } => {
            // Phase 3c: writeback + compound user return. Results come
            // back as `[ret_leaves..., self_writeback_leaves...]`.
            let arg_slots: Vec<RawSlot> = args.iter().map(|a| vm.read_value(*a)).collect();
            let mut dests: Vec<LocalId> = Vec::with_capacity(ret_dests.len() + self_dests.len());
            dests.extend_from_slice(ret_dests);
            dests.extend_from_slice(self_dests);
            vm.call_function(*target, arg_slots, None, dests);
        }
        InstKind::FuncAddr { target } => {
            // Phase 3a: a function pointer is represented in the VM as the
            // raw FuncId index encoded into a u64. `CallIndirect` /
            // `MakeClosure` recover it as `FuncId(slot.u64 as u32)`.
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_u64(target.0 as u64));
            }
        }
        InstKind::MakeClosure { target, captures, capture_tys } => {
            // Phase 3a: heap-allocate the env `[fn_ptr][cap0][cap1]...`,
            // mirroring the AOT layout (8-byte slots, fn_ptr at +0,
            // capture `i` at +(i+1)*8). The fn_ptr stores the FuncId so
            // CallIndirect can dispatch back into the VM.
            let env_size = ((1 + captures.len()) as u64) * 8;
            let addr = host.alloc_at(env_size, 0);
            host.ptr_write(addr, 0, RawSlot::from_u64(target.0 as u64), Type::U64);
            for (i, (cap, cap_ty)) in captures.iter().zip(capture_tys.iter()).enumerate() {
                let v = vm.read_value(*cap);
                host.ptr_write(addr, ((i + 1) * 8) as u64, v, *cap_ty);
            }
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_u64(addr));
            }
        }
        InstKind::ParFor { body, env, from, until } => {
            // CONCURRENCY A2-b-2: the IR VM is a sequential lane, and
            // one chunk is a legal split. `[from, until)` whole, on
            // this thread, in order — which is also what makes the VM
            // the lane that says what a `parallel for` *means*.
            let env_v = vm.read_value(*env);
            let from_v = vm.read_value(*from);
            let until_v = vm.read_value(*until);
            vm.call_function(*body, vec![env_v, from_v, until_v], None, Vec::new());
        }
        InstKind::TaskSpawn { body, env, .. } => {
            // CONCURRENCY B2: a sequential lane runs the task now —
            // the child finishing before its parent looks is a legal
            // schedule — and hands back the "already done" handle.
            // The env is this frame's slot and outlives the call.
            let env_v = vm.read_value(*env);
            vm.call_function(*body, vec![env_v], None, Vec::new());
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_u64(0));
            }
        }
        InstKind::CallIndirect { callee, args, .. } => {
            // Phase 3a: env-based indirect call. `callee` is an env_ptr;
            // fn_ptr lives at env+0. The lifted closure body's first
            // parameter is the env_ptr, so prepend it to the user args.
            let env_ptr = unsafe { vm.read_value(*callee).u64 };
            let fn_ptr = host
                .ptr_read(env_ptr, 0, Type::U64)
                .map(|s| unsafe { s.u64 })
                .unwrap_or(0);
            let target = compiler_ir::FuncId(fn_ptr as u32);
            let mut arg_slots: Vec<RawSlot> = Vec::with_capacity(args.len() + 1);
            arg_slots.push(RawSlot::from_u64(env_ptr));
            for a in args {
                arg_slots.push(vm.read_value(*a));
            }
            let return_dest = inst.result.map(|(vid, _)| vid);
            vm.call_function(target, arg_slots, return_dest, Vec::new());
        }
        InstKind::VtableAddr { trait_sym, struct_sym } => {
            // Phase 3b: materialise the vtable on the heap and yield its
            // address (a U64). A later PtrRead recovers the per-method
            // dispatch FuncId.
            let addr = vm.vtable_addr(*trait_sym, *struct_sym);
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_u64(addr));
            }
        }
        InstKind::CallIndirectFn { callee, args, .. } => {
            // Phase 3b: raw fn-pointer indirect call (no implicit env).
            // `callee` is already a FuncId (loaded out of a vtable slot).
            let target = compiler_ir::FuncId(unsafe { vm.read_value(*callee).u64 } as u32);
            let arg_slots: Vec<RawSlot> = args.iter().map(|a| vm.read_value(*a)).collect();
            let return_dest = inst.result.map(|(vid, _)| vid);
            vm.call_function(target, arg_slots, return_dest, Vec::new());
        }
        InstKind::CallIndirectFnStruct { callee, args, dests, .. }
        | InstKind::CallIndirectFnTuple { callee, args, dests, .. }
        | InstKind::CallIndirectFnEnum { callee, args, dests, .. } => {
            // Phase 3b: indirect call returning a compound (struct/tuple/
            // enum). The compound leaves fan out into `dests`, mirroring
            // the direct-call CallStruct/CallTuple/CallEnum lowering.
            let target = compiler_ir::FuncId(unsafe { vm.read_value(*callee).u64 } as u32);
            let arg_slots: Vec<RawSlot> = args.iter().map(|a| vm.read_value(*a)).collect();
            vm.call_function(target, arg_slots, None, dests.clone());
        }
        _ => unreachable!("exec_calls was handed an instruction it does not own"),
    }
}

/// Output, and the constant blobs it reads from.
fn exec_printing(vm: &mut Vm, inst: &Instruction) {
    let host = vm.host();
    match &inst.kind {
        InstKind::Print { value, value_ty, newline, stderr } => {
            let v = vm.read_value(*value);
            let text = format_scalar(host, v, *value_ty);
            emit_text(host, &text, *newline, *stderr);
        }
        InstKind::PrintStr { message, newline, stderr, .. } => {
            let text = vm
                .interner()
                .and_then(|i| i.resolve(*message))
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("printstr #{}", message.to_usize()));
            emit_text(host, &text, *newline, *stderr);
        }
        InstKind::PrintRaw { text, newline, stderr } => {
            emit_text(host, text, *newline, *stderr);
        }
        InstKind::ConstStr { message, .. } => {
            if let Some(interner) = vm.interner() {
                let text = interner.resolve(*message).unwrap_or("");
                let addr = host.alloc_str_bytes(text.as_bytes());
                if let Some((vid, _)) = inst.result {
                    vm.write_value(vid, RawSlot::from_u64(addr));
                }
            }
        }
        InstKind::ConstBytesAddr { bytes } => {
            // CONST-ARRAY: the compiled lanes read this straight out
            // of `.rodata`. The VM has no such section, so it
            // materialises the blob once per content and hands back
            // the same address every time — an index inside a loop
            // must not keep allocating, and the table has to keep the
            // identity a read-only symbol would have.
            let blob = bytes.clone();
            let addr = vm.const_bytes_addr(&blob);
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_u64(addr));
            }
        }
        InstKind::ConstStrBytes { bytes } => {
            let addr = host.alloc_str_bytes(bytes);
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_u64(addr));
            }
        }
        _ => unreachable!("exec_printing was handed an instruction it does not own"),
    }
}

/// Stack-array slots.
fn exec_arrays(vm: &mut Vm, inst: &Instruction) {
    let host = vm.host();
    match &inst.kind {
        InstKind::ArrayLoad { slot, index, elem_ty } => {
            let idx = vm.read_value(*index);
            let base = vm.current_frame().array_bases[slot.0 as usize];
            let stride = vm.current_frame().array_strides[slot.0 as usize];
            let addr = base + unsafe { idx.u64 } * stride;
            if let Some((vid, _)) = inst.result {
                let result = host.ptr_read(addr, 0, *elem_ty);
                if let Some(slot_val) = result {
                    vm.write_value(vid, slot_val);
                }
            }
        }
        InstKind::ArrayStore { slot, index, value, elem_ty } => {
            let idx = vm.read_value(*index);
            let val = vm.read_value(*value);
            let base = vm.current_frame().array_bases[slot.0 as usize];
            let stride = vm.current_frame().array_strides[slot.0 as usize];
            let addr = base + unsafe { idx.u64 } * stride;
            host.ptr_write(addr, 0, val, *elem_ty);
        }
        _ => unreachable!("exec_arrays was handed an instruction it does not own"),
    }
}

/// The heap, and reading / writing through a pointer.
fn exec_heap_and_pointer(vm: &mut Vm, inst: &Instruction) {
    let host = vm.host();
    match &inst.kind {
        InstKind::HeapAlloc { size, site, .. } => {
            let sz = vm.read_value(*size);
            let packed = vm.module().packed_site(*site);
            // The file is noted rather than passed: the profiler keys
            // on the position so every engine agrees, and only the
            // report wants the name.
            host.note_alloc_site_file(packed, vm.module().site_file(*site));
            let addr = host.alloc_at(unsafe { sz.u64 }, packed);
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_u64(addr));
            }
        }
        InstKind::HeapRealloc { ptr, new_size, site, .. } => {
            let p = vm.read_value(*ptr);
            let ns = vm.read_value(*new_size);
            let (p_u64, ns_u64) = (unsafe { p.u64 }, unsafe { ns.u64 });
            let addr = if p_u64 == 0 {
                // A null resize is an allocation, and gets the call
                // site the way `HeapAlloc` does (M2 + D2) — most
                // stdlib collections grow through this shape, so a
                // report that cannot name it names nothing.
                let packed = vm.module().packed_site(*site);
                host.note_alloc_site_file(packed, vm.module().site_file(*site));
                host.alloc_at(ns_u64, packed)
            } else {
                // A real resize keeps the site its block already had.
                host.realloc(p_u64, ns_u64)
            };
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_u64(addr));
            }
        }
        InstKind::HeapFree { ptr, site, .. } => {
            let p = vm.read_value(*ptr);
            let packed = vm.module().packed_site(*site);
            if host.heap_check_on() {
                let frames = vm.backtrace_frames();
                let names = frames.iter().map(|(name, _)| name.as_str());
                host.note_free_culprit(interp_culprit(names));
            }
            host.free_at(unsafe { p.u64 }, packed, vm.module().site_file(*site));
        }
        InstKind::HeapCheckFree { ptr, site } => {
            if vm.heap_poison_on() {
                let p = unsafe { vm.read_value(*ptr).u64 };
                if let Some(message) = host.heap_probe_free(p) {
                    vm.memory_fault_at(message, *site);
                }
            }
        }
        InstKind::HeapPoison { ptr, size, site } => {
            let p = unsafe { vm.read_value(*ptr).u64 };
            let n = unsafe { vm.read_value(*size).u64 };
            let packed = vm.module().packed_site(*site);
            host.heap_poison_range(p, n, packed, vm.module().site_file(*site));
        }
        InstKind::HeapCheck { ptr, offset, len, write, site } => {
            if vm.heap_poison_on() {
                let base = unsafe { vm.read_value(*ptr).u64 };
                let off = offset.map_or(0, |o| unsafe { vm.read_value(o).u64 });
                let len = unsafe { vm.read_value(*len).u64 };
                if let Some(message) = host.heap_probe(base.wrapping_add(off), len, *write) {
                    vm.memory_fault_at(message, *site);
                }
            }
        }
        InstKind::PtrRead { ptr, offset, elem_ty } => {
            let p = vm.read_value(*ptr);
            let off = vm.read_value(*offset);
            let (addr, offset) = (unsafe { p.u64 }, unsafe { off.u64 });
            match host.ptr_read(addr, offset, *elem_ty) {
                Some(slot) => {
                    if let Some((vid, _)) = inst.result {
                        vm.write_value(vid, slot);
                    }
                }
                // Nothing holds these bytes: a read of freed memory, of
                // a zero-size allocation, or past the end of one. The
                // tree-walker stops here too ("Invalid memory access in
                // ptr_read"); the compiled lanes read whatever the
                // address holds.
                None => vm.memory_fault(format!(
                    "invalid memory access: no allocation holds the `{elem_ty}` read at 0x{addr:x} + {offset}"
                )),
            }
        }
        InstKind::PtrWrite { ptr, offset, value, value_ty } => {
            let p = vm.read_value(*ptr);
            let off = vm.read_value(*offset);
            let v = vm.read_value(*value);
            host.ptr_write(unsafe { p.u64 }, unsafe { off.u64 }, v, *value_ty);
        }
        _ => unreachable!("exec_heap_and_pointer was handed an instruction it does not own"),
    }
}

/// `str` values: length, concatenation, comparison, conversion.
fn exec_strings(vm: &mut Vm, inst: &Instruction) {
    let host = vm.host();
    match &inst.kind {
        InstKind::StrLen { value } => {
            let v = vm.read_value(*value);
            let len = host.string_len(unsafe { v.u64 });
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_u64(len));
            }
        }
        InstKind::StrConcat { a, b } => {
            let l = vm.read_value(*a);
            let r = vm.read_value(*b);
            let addr = host.concat_strings(unsafe { l.u64 }, unsafe { r.u64 });
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_u64(addr));
            }
        }
        InstKind::StrEq { a, b } => {
            let l = unsafe { vm.read_value(*a).u64 };
            let r = unsafe { vm.read_value(*b).u64 };
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_bool(host.str_eq(l, r)));
            }
        }
        InstKind::StrFromBytes { ptr, len } => {
            let p = unsafe { vm.read_value(*ptr).u64 };
            let n = unsafe { vm.read_value(*len).u64 };
            let addr = host.str_from_bytes(p, n);
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_u64(addr));
            }
        }
        InstKind::ToString { value, value_ty } => {
            let v = vm.read_value(*value);
            let addr = host.to_string_value(v, *value_ty);
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_u64(addr));
            }
        }
        InstKind::Format { value, value_ty, spec } => {
            // STR-INTERP-FMT: same shape as ToString, plus the packed
            // spec the parser fixed at compile time.
            let v = vm.read_value(*value);
            let addr = host.format_value(v, *value_ty, *spec);
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_u64(addr));
            }
        }
        _ => unreachable!("exec_strings was handed an instruction it does not own"),
    }
}

/// The allocator stack, the range operations, and the allocation
/// counters.
fn exec_allocator_and_memory(vm: &mut Vm, inst: &Instruction) {
    let host = vm.host();
    match &inst.kind {
        InstKind::MemCopy { src, dest, size } => {
            // Phase 3c: libc memcpy (toylang arg order src, dest, size).
            let s = unsafe { vm.read_value(*src).u64 };
            let d = unsafe { vm.read_value(*dest).u64 };
            let n = unsafe { vm.read_value(*size).u64 };
            host.mem_copy(s, d, n);
        }
        InstKind::MemMove { src, dest, size } => {
            // MEMORY-ACCESS M0: memcpy's overlap-tolerant sibling,
            // same toylang argument order.
            let s = unsafe { vm.read_value(*src).u64 };
            let d = unsafe { vm.read_value(*dest).u64 };
            let n = unsafe { vm.read_value(*size).u64 };
            host.mem_move(s, d, n);
        }
        InstKind::MemEq { a, b, size } => {
            let av = unsafe { vm.read_value(*a).u64 };
            let bv = unsafe { vm.read_value(*b).u64 };
            let n = unsafe { vm.read_value(*size).u64 };
            let eq = host.mem_eq(av, bv, n);
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_bool(eq));
            }
        }
        InstKind::MemFind { ptr, len, byte } => {
            let p = unsafe { vm.read_value(*ptr).u64 };
            let n = unsafe { vm.read_value(*len).u64 };
            let b = unsafe { vm.read_value(*byte).u64 } as u8;
            let at = host.mem_find(p, n, b);
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_u64(at));
            }
        }
        InstKind::MemFindSeq { hay, hay_len, needle, needle_len } => {
            let h = unsafe { vm.read_value(*hay).u64 };
            let hn = unsafe { vm.read_value(*hay_len).u64 };
            let n = unsafe { vm.read_value(*needle).u64 };
            let nn = unsafe { vm.read_value(*needle_len).u64 };
            let at = host.mem_find_seq(h, hn, n, nn);
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_u64(at));
            }
        }
        InstKind::MemSet { dest, byte, size } => {
            // The fill value is a `u8`; the slot carries it in the
            // low byte.
            let d = unsafe { vm.read_value(*dest).u64 };
            let b = unsafe { vm.read_value(*byte).u64 } as u8;
            let n = unsafe { vm.read_value(*size).u64 };
            host.mem_set(d, b, n);
        }
        InstKind::AllocPush { handle } => {
            let h = vm.read_value(*handle);
            host.alloc_push(unsafe { h.u64 });
        }
        InstKind::AllocPop => {
            host.alloc_pop();
        }
        InstKind::AllocCurrent => {
            let handle = host.alloc_current();
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_u64(handle));
            }
        }
        InstKind::PtrIsNull { ptr } => {
            let p = vm.read_value(*ptr);
            let is_null = unsafe { p.u64 } == 0;
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_bool(is_null));
            }
        }
        InstKind::PtrEq { a, b } => {
            let pa = vm.read_value(*a);
            let pb = vm.read_value(*b);
            let eq = unsafe { pa.u64 } == unsafe { pb.u64 };
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_bool(eq));
            }
        }
        // MEMORY_PROFILING M4. The interpreter's counters are always
        // being kept, so there is nothing for `MemStatEnable` to turn
        // on here — only the compiled runtime gates counting.
        InstKind::MemStat { stat } => {
            let value = frontend::ast::MemStat::from_code(*stat)
                .map(|s| host.mem_stat(s))
                .unwrap_or(0);
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_u64(value));
            }
        }
        InstKind::MemStatEnable => {}
        InstKind::RecordAllocatorLayout { name, managed, live, free_blocks, largest } => {
            let name_str = host.read_str(unsafe { vm.read_value(*name).u64 });
            let managed = unsafe { vm.read_value(*managed).u64 };
            let live = unsafe { vm.read_value(*live).u64 };
            let free_blocks = unsafe { vm.read_value(*free_blocks).u64 };
            let largest = unsafe { vm.read_value(*largest).u64 };
            host.record_allocator_layout(&name_str, managed, live, free_blocks, largest);
        }
        _ => unreachable!("exec_allocator_and_memory was handed an instruction it does not own"),
    }
}

/// The 128-bit vector instructions (SIMD).
fn exec_simd(vm: &mut Vm, inst: &Instruction) {
    let host = vm.host();
    match &inst.kind {
        // SIMD: a vector is one slot holding its 16-byte image, so
        // these arms are ordinary value-in / value-out instructions.
        // The lane work itself lives in `crate::simd`.
        InstKind::SimdSplat { value, ty } => {
            let scalar = vm.read_value(*value);
            let bytes = crate::simd::splat(scalar, *ty);
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_v128(bytes));
            }
        }
        // Lane by lane through the host's typed heap access, not as
        // sixteen raw bytes: that is how `Vec<T>::push` put the
        // elements there, and reading them back the same way is what
        // makes a vector load see what the collection wrote.
        InstKind::SimdLoad { ptr, offset, ty } => {
            let addr = unsafe { vm.read_value(*ptr).u64 };
            let off = unsafe { vm.read_value(*offset).u64 };
            let lane_ty = ty.lane();
            let width = ty.lane_bytes() as u64;
            let mut bytes = [0u8; 16];
            for k in 0..ty.lanes() {
                let slot = host
                    .ptr_read(addr, off + k as u64 * width, lane_ty)
                    .unwrap_or_default();
                bytes = crate::simd::insert(bytes, k, slot, *ty);
            }
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_v128(bytes));
            }
        }
        InstKind::SimdStore { ptr, offset, value, ty } => {
            let addr = unsafe { vm.read_value(*ptr).u64 };
            let off = unsafe { vm.read_value(*offset).u64 };
            let bytes = vm.read_value(*value).read_v128();
            let lane_ty = ty.lane();
            let width = ty.lane_bytes() as u64;
            for k in 0..ty.lanes() {
                let lane = crate::simd::extract(bytes, k, *ty);
                host.ptr_write(addr, off + k as u64 * width, lane, lane_ty);
            }
        }
        InstKind::SimdExtract { value, lane, ty } => {
            let bytes = vm.read_value(*value).read_v128();
            let scalar = crate::simd::extract(bytes, *lane as usize, *ty);
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, scalar);
            }
        }
        InstKind::SimdInsert { value, lane, scalar, ty } => {
            let bytes = vm.read_value(*value).read_v128();
            let s = vm.read_value(*scalar);
            let out = crate::simd::insert(bytes, *lane as usize, s, *ty);
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_v128(out));
            }
        }
        InstKind::SimdSelect { mask, a, b, ty } => {
            let m = vm.read_value(*mask).read_v128();
            let av = vm.read_value(*a).read_v128();
            let bv = vm.read_value(*b).read_v128();
            let out = crate::simd::select(m, av, bv, *ty);
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_v128(out));
            }
        }
        InstKind::SimdReduce { value, op, ty } => {
            let bytes = vm.read_value(*value).read_v128();
            let out = crate::simd::reduce(bytes, *op, *ty);
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, out);
            }
        }
        InstKind::SimdTest { value, all, ty } => {
            let bytes = vm.read_value(*value).read_v128();
            let out = crate::simd::test(bytes, *all, *ty);
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_bool(out));
            }
        }
        InstKind::SimdBitmask { value, ty } => {
            let bytes = vm.read_value(*value).read_v128();
            let out = crate::simd::bitmask(bytes, *ty);
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_u64(out));
            }
        }
        InstKind::SimdSwizzle { table, indices } => {
            let t = vm.read_value(*table).read_v128();
            let i = vm.read_value(*indices).read_v128();
            let out = crate::simd::swizzle(t, i);
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_v128(out));
            }
        }
        // The slot already holds the 16-byte image, and a bitcast
        // changes only how the *next* instruction decodes it — so
        // there are no bytes to move.
        InstKind::SimdShuffle { a, b, mask, ty } => {
            let av = vm.read_value(*a).read_v128();
            let bv = vm.read_value(*b).read_v128();
            let out = crate::simd::shuffle(av, bv, mask, *ty);
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_v128(out));
            }
        }
        InstKind::SimdBitcast { value, .. } => {
            let bytes = vm.read_value(*value).read_v128();
            if let Some((vid, _)) = inst.result {
                vm.write_value(vid, RawSlot::from_v128(bytes));
            }
        }
        _ => unreachable!("exec_simd was handed an instruction it does not own"),
    }
}

fn const_to_slot(c: Const) -> RawSlot {
    match c {
        Const::I64(v) => RawSlot::from_i64(v),
        Const::U64(v) => RawSlot::from_u64(v),
        Const::I8(v) => RawSlot::from_i64(v as i64),
        Const::U8(v) => RawSlot::from_u64(v as u64),
        Const::I16(v) => RawSlot::from_i64(v as i64),
        Const::U16(v) => RawSlot::from_u64(v as u64),
        Const::I32(v) => RawSlot::from_i64(v as i64),
        Const::U32(v) => RawSlot::from_u64(v as u64),
        Const::F64(v) => RawSlot::from_f64(v),
        Const::F32(v) => RawSlot::from_f32(v),
        Const::Bool(v) => RawSlot::from_bool(v),
    }
}

/// Whether `ty` is an unsigned integer (drives Div/Rem signedness and
/// comparison interpretation).
fn is_unsigned(ty: Type) -> bool {
    ty.is_unsigned() || ty == Type::Bool
}

/// NUM-W: a narrow integer slot always holds its value normalised —
/// zero-extended when unsigned, sign-extended when signed — so a
/// later `eq` compares the numbers rather than whatever bits happened
/// to survive a 64-bit computation.
///
/// The arithmetic below is done at 64 bits whatever the operand type
/// is, which left `200u8 * 3u8` sitting in the slot as 600. It printed
/// as 88 (the printer masks) and cast to 88, so the mistake was
/// invisible until something compared it: `200u8 * 3u8 == 88u8` was
/// **false** on the IR VM and true on the tree-walker, the JIT and the
/// AOT binary, all three of which work at the narrow width natively.
/// Found by the COMPILE-TIME-EVAL C0 lane, which compares a folded
/// constant against the same computation done at run time.
fn normalise_narrow(raw: RawSlot, ty: Type) -> RawSlot {
    match int_desc(ty) {
        Some((bits, signed)) if bits < 64 => {
            encode_int(decode_int(unsafe { raw.u64 }, bits, signed), bits, signed)
        }
        _ => raw,
    }
}

fn eval_binop(op: BinOp, lhs: RawSlot, rhs: RawSlot, ty: Type) -> RawSlot {
    let raw = eval_binop_raw(op, lhs, rhs, ty);
    // A comparison produces a `bool` regardless of the operand width;
    // everything else produces a value of the operand type.
    if op.produces_bool() {
        raw
    } else {
        normalise_narrow(raw, ty)
    }
}

fn eval_binop_raw(op: BinOp, lhs: RawSlot, rhs: RawSlot, ty: Type) -> RawSlot {
    use compiler_ir::BinOp::*;
    let is_f64 = matches!(ty, Type::F64);
    let is_f32 = matches!(ty, Type::F32);
    let unsigned = is_unsigned(ty);
    match op {
        // Arithmetic: result type == operand type.
        Add if is_f64 => RawSlot::from_f64(unsafe { lhs.f64 + rhs.f64 }),
        Sub if is_f64 => RawSlot::from_f64(unsafe { lhs.f64 - rhs.f64 }),
        Mul if is_f64 => RawSlot::from_f64(unsafe { lhs.f64 * rhs.f64 }),
        Div if is_f64 => RawSlot::from_f64(unsafe { lhs.f64 / rhs.f64 }),
        Rem if is_f64 => RawSlot::from_f64(unsafe { lhs.f64 % rhs.f64 }),
        // SIMD-F32: single precision, values stored as zero-extended
        // bit patterns (see `RawSlot::from_f32`).
        Add if is_f32 => RawSlot::from_f32(lhs.read_f32() + rhs.read_f32()),
        Sub if is_f32 => RawSlot::from_f32(lhs.read_f32() - rhs.read_f32()),
        Mul if is_f32 => RawSlot::from_f32(lhs.read_f32() * rhs.read_f32()),
        Div if is_f32 => RawSlot::from_f32(lhs.read_f32() / rhs.read_f32()),
        Rem if is_f32 => RawSlot::from_f32(lhs.read_f32() % rhs.read_f32()),
        Add => RawSlot::from_i64(unsafe { lhs.i64.wrapping_add(rhs.i64) }),
        Sub => RawSlot::from_i64(unsafe { lhs.i64.wrapping_sub(rhs.i64) }),
        Mul => RawSlot::from_i64(unsafe { lhs.i64.wrapping_mul(rhs.i64) }),
        Div if unsigned => RawSlot::from_u64(unsafe { lhs.u64.wrapping_div(rhs.u64) }),
        Rem if unsigned => RawSlot::from_u64(unsafe { lhs.u64.wrapping_rem(rhs.u64) }),
        Div => RawSlot::from_i64(unsafe { lhs.i64.wrapping_div(rhs.i64) }),
        Rem => RawSlot::from_i64(unsafe { lhs.i64.wrapping_rem(rhs.i64) }),
        // Comparisons: dispatch on operand type, result is bool.
        Eq if is_f64 => RawSlot::from_bool(unsafe { lhs.f64 == rhs.f64 }),
        Ne if is_f64 => RawSlot::from_bool(unsafe { lhs.f64 != rhs.f64 }),
        Lt if is_f64 => RawSlot::from_bool(unsafe { lhs.f64 < rhs.f64 }),
        Le if is_f64 => RawSlot::from_bool(unsafe { lhs.f64 <= rhs.f64 }),
        Gt if is_f64 => RawSlot::from_bool(unsafe { lhs.f64 > rhs.f64 }),
        Ge if is_f64 => RawSlot::from_bool(unsafe { lhs.f64 >= rhs.f64 }),
        Eq if is_f32 => RawSlot::from_bool(lhs.read_f32() == rhs.read_f32()),
        Ne if is_f32 => RawSlot::from_bool(lhs.read_f32() != rhs.read_f32()),
        Lt if is_f32 => RawSlot::from_bool(lhs.read_f32() < rhs.read_f32()),
        Le if is_f32 => RawSlot::from_bool(lhs.read_f32() <= rhs.read_f32()),
        Gt if is_f32 => RawSlot::from_bool(lhs.read_f32() > rhs.read_f32()),
        Ge if is_f32 => RawSlot::from_bool(lhs.read_f32() >= rhs.read_f32()),
        Eq => RawSlot::from_bool(unsafe { lhs.u64 == rhs.u64 }),
        Ne => RawSlot::from_bool(unsafe { lhs.u64 != rhs.u64 }),
        Lt if unsigned => RawSlot::from_bool(unsafe { lhs.u64 < rhs.u64 }),
        Le if unsigned => RawSlot::from_bool(unsafe { lhs.u64 <= rhs.u64 }),
        Gt if unsigned => RawSlot::from_bool(unsafe { lhs.u64 > rhs.u64 }),
        Ge if unsigned => RawSlot::from_bool(unsafe { lhs.u64 >= rhs.u64 }),
        Lt => RawSlot::from_bool(unsafe { lhs.i64 < rhs.i64 }),
        Le => RawSlot::from_bool(unsafe { lhs.i64 <= rhs.i64 }),
        Gt => RawSlot::from_bool(unsafe { lhs.i64 > rhs.i64 }),
        Ge => RawSlot::from_bool(unsafe { lhs.i64 >= rhs.i64 }),
        // Bitwise / shift: integer, width-agnostic on the raw bits.
        BitAnd => RawSlot::from_u64(unsafe { lhs.u64 & rhs.u64 }),
        BitOr => RawSlot::from_u64(unsafe { lhs.u64 | rhs.u64 }),
        BitXor => RawSlot::from_u64(unsafe { lhs.u64 ^ rhs.u64 }),
        // The amount is taken modulo the width (`1u8 << 9u64` is 2), as
        // the compiled lanes' shifts do; a narrow value sits extended to
        // 64 bits, so the 64-bit shift of it is the narrow one.
        Shl => RawSlot::from_u64(unsafe { lhs.u64.wrapping_shl(shift_amount(rhs, ty)) }),
        Shr if unsigned => RawSlot::from_u64(unsafe { lhs.u64.wrapping_shr(shift_amount(rhs, ty)) }),
        Shr => RawSlot::from_i64(unsafe { lhs.i64.wrapping_shr(shift_amount(rhs, ty)) }),
        Min if is_f64 => RawSlot::from_f64(unsafe { lhs.f64.min(rhs.f64) }),
        Max if is_f64 => RawSlot::from_f64(unsafe { lhs.f64.max(rhs.f64) }),
        Min if is_f32 => RawSlot::from_f32(lhs.read_f32().min(rhs.read_f32())),
        Max if is_f32 => RawSlot::from_f32(lhs.read_f32().max(rhs.read_f32())),
        Min if unsigned => RawSlot::from_u64(unsafe { lhs.u64.min(rhs.u64) }),
        Max if unsigned => RawSlot::from_u64(unsafe { lhs.u64.max(rhs.u64) }),
        Min => RawSlot::from_i64(unsafe { lhs.i64.min(rhs.i64) }),
        Max => RawSlot::from_i64(unsafe { lhs.i64.max(rhs.i64) }),
        Pow => RawSlot::from_f64(unsafe { lhs.f64.powf(rhs.f64) }),
    }
}

fn eval_unaryop(op: UnaryOp, operand: RawSlot, ty: Type) -> RawSlot {
    // Same reason as `eval_binop`: `~0u8` is 255, not 18446744073709551615.
    let raw = eval_unaryop_raw(op, operand, ty);
    if matches!(op, UnaryOp::LogicalNot) {
        raw
    } else {
        normalise_narrow(raw, ty)
    }
}

fn eval_unaryop_raw(op: UnaryOp, operand: RawSlot, ty: Type) -> RawSlot {
    use compiler_ir::UnaryOp::*;
    match op {
        Neg if matches!(ty, Type::F64) => RawSlot::from_f64(unsafe { -(operand.f64) }),
        Neg if matches!(ty, Type::F32) => RawSlot::from_f32(-operand.read_f32()),
        Neg => RawSlot::from_i64(unsafe { -(operand.i64) }),
        BitNot => RawSlot::from_u64(unsafe { !(operand.u64) }),
        LogicalNot => RawSlot::from_bool(unsafe { !(operand.bool) }),
        Abs if matches!(ty, Type::F64) => RawSlot::from_f64(unsafe { operand.f64.abs() }),
        Abs if matches!(ty, Type::F32) => RawSlot::from_f32(operand.read_f32().abs()),
        Abs => RawSlot::from_i64(unsafe { operand.i64.wrapping_abs() }),
        Sqrt => RawSlot::from_f64(unsafe { operand.f64.sqrt() }),
        Floor => RawSlot::from_f64(unsafe { operand.f64.floor() }),
        Ceil => RawSlot::from_f64(unsafe { operand.f64.ceil() }),
        Sin => RawSlot::from_f64(unsafe { operand.f64.sin() }),
        Cos => RawSlot::from_f64(unsafe { operand.f64.cos() }),
        Tan => RawSlot::from_f64(unsafe { operand.f64.tan() }),
        Log => RawSlot::from_f64(unsafe { operand.f64.ln() }),
        Log2 => RawSlot::from_f64(unsafe { operand.f64.log2() }),
        Exp => RawSlot::from_f64(unsafe { operand.f64.exp() }),
    }
}

/// Integer type descriptor: `(bit_width, is_signed)`. `None` for
/// non-integer types (handled separately or passed through).
/// A shift's amount modulo the width of the value shifted.
fn shift_amount(rhs: RawSlot, ty: Type) -> u32 {
    let bits = int_desc(ty).map_or(64, |(b, _)| b as u64);
    (unsafe { rhs.u64 } % bits) as u32
}

fn int_desc(ty: Type) -> Option<(u32, bool)> {
    match ty {
        Type::I8 => Some((8, true)),
        Type::U8 => Some((8, false)),
        Type::I16 => Some((16, true)),
        Type::U16 => Some((16, false)),
        Type::I32 => Some((32, true)),
        Type::U32 => Some((32, false)),
        Type::I64 => Some((64, true)),
        Type::U64 => Some((64, false)),
        Type::Bool => Some((8, false)),
        _ => None,
    }
}

/// Truncate `raw` low bits to `bits` and interpret per `signed`.
fn decode_int(raw: u64, bits: u32, signed: bool) -> i128 {
    if bits >= 64 {
        return if signed { raw as i64 as i128 } else { raw as i128 };
    }
    let mask = (1u64 << bits) - 1;
    let low = raw & mask;
    if signed && (low >> (bits - 1)) & 1 == 1 {
        // sign-extend
        (low as i128) - (1i128 << bits)
    } else {
        low as i128
    }
}

/// Encode integer `v` into a `RawSlot` of integer type `(bits, signed)`.
fn encode_int(v: i128, bits: u32, signed: bool) -> RawSlot {
    if bits >= 64 {
        return if signed {
            RawSlot::from_i64(v as i64)
        } else {
            RawSlot::from_u64(v as u64)
        };
    }
    let mask = (1u128 << bits) - 1;
    let low = (v as u128) & mask;
    if signed {
        // sign-extend the masked low bits to i64
        let sign = (low >> (bits - 1)) & 1 == 1;
        let ext = if sign { (low as i128) - (1i128 << bits) } else { low as i128 };
        RawSlot::from_i64(ext as i64)
    } else {
        RawSlot::from_u64(low as u64)
    }
}

fn eval_cast(value: RawSlot, from: Type, to: Type) -> RawSlot {
    // Float involvement is handled explicitly; everything else is an
    // integer-to-integer width/signedness conversion.
    match (int_desc(from), int_desc(to), from, to) {
        // int -> int (covers widening, narrowing, signed/unsigned reinterpret)
        (Some((fb, fs)), Some((tb, ts)), _, _) => {
            let v = decode_int(unsafe { value.u64 }, fb, fs);
            encode_int(v, tb, ts)
        }
        // int -> f64
        (Some((fb, fs)), None, _, Type::F64) => {
            let v = decode_int(unsafe { value.u64 }, fb, fs);
            RawSlot::from_f64(v as f64)
        }
        // int -> f32 (SIMD-F32): round-to-nearest.
        (Some((fb, fs)), None, _, Type::F32) => {
            let v = decode_int(unsafe { value.u64 }, fb, fs);
            RawSlot::from_f32(v as f32)
        }
        // f64 -> int (truncate toward zero)
        (None, Some((tb, ts)), Type::F64, _) => {
            let f = unsafe { value.f64 };
            encode_int(f as i128, tb, ts)
        }
        // f64 -> f32 (SIMD-F32): demote, round-to-nearest.
        (None, None, Type::F64, Type::F32) => {
            RawSlot::from_f32(unsafe { value.f64 as f32 })
        }
        // f32 -> int (SIMD-F32): truncate toward zero via f64 — every
        // f32 is exactly representable as f64, so the saturating
        // encode matches a native f32 conversion.
        (None, Some((tb, ts)), Type::F32, _) => {
            let f = value.read_f32();
            encode_int(f as f64 as i128, tb, ts)
        }
        // f32 -> f64 (SIMD-F32): promote, exact.
        (None, None, Type::F32, Type::F64) => {
            RawSlot::from_f64(value.read_f32() as f64)
        }
        // float -> float same width, and any other shape: pass through.
        _ => value,
    }
}

/// RUNTIME-LIB P0-A: one place where a print instruction's two flags
/// pick the host call, so the three print instructions cannot drift
/// apart on which stream they use.
fn emit_text(host: &dyn VmHost, text: &str, newline: bool, stderr: bool) {
    match (stderr, newline) {
        (false, false) => host.print_text(text),
        (false, true) => host.println_text(text),
        (true, false) => host.eprint_text(text),
        (true, true) => host.eprintln_text(text),
    }
}

fn format_scalar(host: &dyn VmHost, slot: RawSlot, ty: Type) -> String {
    match ty {
        Type::I64 => format!("{}", unsafe { slot.i64 }),
        Type::U64 => format!("{}", unsafe { slot.u64 }),
        Type::I8 => format!("{}", unsafe { slot.i64 as i8 }),
        Type::U8 => format!("{}", unsafe { slot.u64 as u8 }),
        Type::I16 => format!("{}", unsafe { slot.i64 as i16 }),
        Type::U16 => format!("{}", unsafe { slot.u64 as u16 }),
        Type::I32 => format!("{}", unsafe { slot.i64 as i32 }),
        Type::U32 => format!("{}", unsafe { slot.u64 as u32 }),
        Type::F64 => crate::heap::format_f64(unsafe { slot.f64 }),
        Type::F32 => crate::heap::format_f32(slot.read_f32()),
        Type::Bool => format!("{}", unsafe { slot.bool }),
        Type::Str => host.read_str(unsafe { slot.u64 }),
        Type::Vector(v) => crate::simd::format(slot.read_v128(), v),
        _ => format!("{:?}", unsafe { slot.u64 }),
    }
}

/// HEAP-CHECK H0b: the innermost frame that is not a `Drop` impl or
/// drop glue -- the same rule as `interpreter::heap::heap_check_culprit`
/// and `toylang_rt`'s, which this crate cannot depend on.
fn interp_culprit<'a>(innermost_first: impl Iterator<Item = &'a str>) -> &'a str {
    for name in innermost_first {
        if name.ends_with("::drop") || name.starts_with("drop_glue") {
            continue;
        }
        return name;
    }
    ""
}
