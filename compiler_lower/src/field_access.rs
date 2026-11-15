//! Field-access read paths.
//!
//! Lowers `obj.field` and `obj.0` style reads from struct /
//! tuple bindings, plus the chain-resolution helpers used by
//! both reads and writes.
//!
//! - `lower_field_access`: top-level read of `obj.field`.
//!   Resolves the leftmost binding via `resolve_field_chain`,
//!   then either emits a scalar load or stashes a pending
//!   struct value for tail-position chained struct returns.
//! - `resolve_field_chain`: walks an `Expr::FieldAccess` /
//!   `Expr::TupleAccess` chain and returns a
//!   `FieldChainResult` (final shape + chain of nested
//!   field / tuple steps).
//! - `resolve_tuple_element_local`: from a tuple binding +
//!   index, descends into the matching `TupleElementShape`
//!   (handles nested struct / tuple element shapes too).
//! - `resolve_field_local`: from a struct field shape +
//!   field name, descends into the matching scalar local or
//!   nested compound shape.

use frontend::ast::{Expr, ExprRef};
use string_interner::{DefaultStringInterner, DefaultSymbol};

use super::array_layout::leaf_scalar_count;
use super::bindings::{Binding, EnumStorage, FieldChainResult, FieldShape, TupleElementShape};
use super::FunctionLower;
use crate::ir::{BinOp, InstKind, LocalId, Type, ValueId};

/// One step of a field / tuple access chain below an array-element
/// read — see [`FunctionLower::resolve_array_element_leaf`].
#[derive(Clone, Copy)]
enum AccessStep {
    Field(DefaultSymbol),
    TupleIdx(usize),
}

/// An array element a `&mut self` method runs on, to store back.
pub(super) struct ElementReceiver {
    info: ArrayElementLeaf,
    storage: super::bindings::ArrayStorage,
    const_i: Option<usize>,
    idx_local: Option<crate::ir::LocalId>,
    leaves: Vec<(crate::ir::LocalId, Type)>,
}

/// A field / tuple chain rooted at an array element, resolved to the
/// single leaf scalar it names: `ps[i].x`, `ps[i].pos.y`,
/// `ts[i].0.x`. `leaf` is the leaf's index within one element in
/// declaration order — the same walk `flatten_struct_locals`
/// produces — and `leaf_ty` its IR type.
pub(super) struct ArrayElementLeaf {
    pub(super) arr_sym: DefaultSymbol,
    pub(super) index_ref: ExprRef,
    pub(super) leaf: usize,
    pub(super) leaf_ty: Type,
}

/// Walk `steps` (innermost first) through `ty` and return the leaf
/// index + type they land on. `Ok(None)` for a shape the walk cannot
/// follow; `Err` for one it can follow to something that is not a
/// scalar leaf.
fn resolve_leaf_path(
    module: &crate::ir::Module,
    mut ty: Type,
    steps: impl Iterator<Item = AccessStep>,
    interner: &DefaultStringInterner,
) -> Result<Option<(usize, Type)>, String> {
    let mut acc = 0usize;
    for step in steps {
        match (ty, step) {
            (Type::Struct(id), AccessStep::Field(field)) => {
                // IR struct fields are keyed by *name string*
                // (`StructDef::fields: Vec<(String, Type)>`), so the
                // symbol resolves through the interner — the same
                // convention `lower_field_access` uses.
                let field_name = interner
                    .resolve(field)
                    .ok_or_else(|| "field name missing in interner".to_string())?;
                let fields = module.struct_def(id).fields.clone();
                let mut found = None;
                for (name, ft) in &fields {
                    if name == field_name {
                        found = Some(*ft);
                        break;
                    }
                    acc += leaf_scalar_count(module, *ft);
                }
                match found {
                    Some(ft) => ty = ft,
                    None => {
                        return Err(format!(
                            "struct has no field `{field_name}`"
                        ))
                    }
                }
            }
            (Type::Tuple(id), AccessStep::TupleIdx(idx)) => {
                let elems = module.tuple_defs[id.0 as usize].clone();
                match idx < elems.len() {
                    true => {
                        acc += elems[..idx]
                            .iter()
                            .map(|t| leaf_scalar_count(module, *t))
                            .sum::<usize>();
                        ty = elems[idx];
                    }
                    false => return Err(format!("tuple has no element at index {idx}")),
                }
            }
            _ => {
                // e.g. `ps[i].0` on a struct element, or a field name
                // on a tuple — report it rather than silently
                // dropping the access.
                return Ok(None);
            }
        }
    }
    match ty {
        // The chain lands on a scalar leaf — the shortcut's target —
        // or on a compound whose leaves are `acc..acc + count`
        // (COMPOUND-CALL-EXPR-POS: `hs[i].e`, read and written leaf by
        // leaf).
        Type::I64 | Type::U64 | Type::F64 | Type::F32 | Type::Bool
        | Type::I8 | Type::U8 | Type::I16 | Type::U16 | Type::I32 | Type::U32
        | Type::Str | Type::Struct(_) | Type::Tuple(_) | Type::Enum(_) => Ok(Some((acc, ty))),
        _ => Ok(None),
    }
}

impl<'a> FunctionLower<'a> {
    /// Read `obj.field` where `obj` resolves to either a struct
    /// binding directly (`p.x`) or another field access (`a.b.c`).
    /// Walks the chain through nested struct fields and returns
    /// either a scalar load or stashes a pending struct value (for
    /// tail-position chained struct returns).
    /// OP-OVERLOAD-CHAIN: when `expr` is an overloaded operator whose
    /// result is a struct, emit it and hand back the field bindings
    /// its leaves live in. `Ok(None)` for anything else, so the
    /// caller's ordinary chain walk runs.
    fn emit_overload_root(
        &mut self,
        expr: &ExprRef,
    ) -> Result<Option<Vec<super::bindings::FieldBinding>>, String> {
        match self.expr_at(expr) {
            Some(Expr::Binary(op, lhs, rhs)) => {
                Ok(self.emit_binary_overload(op.clone(), *lhs, *rhs)?.map(|(_, f)| f))
            }
            Some(Expr::Unary(op, operand)) => {
                Ok(self.emit_unary_overload(op.clone(), *operand)?.map(|(_, f)| f))
            }
            _ => Ok(None),
        }
    }

    /// RANGE-FOR: `r.start` / `r.end` on a range binding -- the local
    /// that holds that bound and its type. `None` for anything else, so
    /// every caller falls through to its struct path unchanged.
    pub(super) fn range_bound(&self, obj: &ExprRef, field: DefaultSymbol) -> Option<(LocalId, Type)> {
        let Some(Expr::Identifier(sym)) = self.expr_at(obj) else {
            return None;
        };
        let Some(Binding::Range { start, end, ty }) = self.bindings.get(sym) else {
            return None;
        };
        match self.interner.resolve(field)? {
            "start" => Some((*start, *ty)),
            "end" => Some((*end, *ty)),
            _ => None,
        }
    }

    /// The expression a field / element chain starts from: `mk()` in
    /// `mk().a.0`.
    fn chain_root(&self, mut expr: ExprRef) -> ExprRef {
        loop {
            match self.expr_at(&expr) {
                Some(Expr::FieldAccess(inner, _)) | Some(Expr::TupleAccess(inner, _)) => {
                    expr = *inner
                }
                _ => return expr,
            }
        }
    }

    /// COMPOUND-CALL-EXPR-POS: when the chain under `obj` starts at a
    /// call returning a struct or tuple, lower the call into fresh
    /// storage and record it in `materialised_roots` so the chain
    /// resolves through it. Returns the root to forget afterwards.
    ///
    /// The storage registers no drop: the tree-walker oracle does not
    /// drop a temporary either, so an owning one is leaked the same way
    /// on every lane rather than freed on some.
    pub(super) fn materialise_chain_root(
        &mut self,
        obj: &ExprRef,
    ) -> Result<Option<ExprRef>, String> {
        if !self.materialised_roots.contains_key(obj)
            && let Some(result) = self.materialise_array_element_place(obj)?
        {
            self.materialised_roots.insert(*obj, result);
            return Ok(Some(*obj));
        }
        let root = self.chain_root(*obj);
        if self.materialised_roots.contains_key(&root) {
            return Ok(None);
        }
        let Some(result) = self.materialise_compound_call(&root)? else {
            return Ok(None);
        };
        self.materialised_roots.insert(root, result);
        Ok(Some(root))
    }

    pub(super) fn forget_chain_root(&mut self, root: Option<ExprRef>) {
        if let Some(root) = root {
            self.materialised_roots.remove(&root);
        }
    }

    /// Lower a struct- or tuple-returning call into fresh storage.
    /// `Ok(None)` for anything else -- a scalar or enum result, or a
    /// call whose target cannot be named before lowering it -- so the
    /// caller's own diagnostics stand.
    fn materialise_compound_call(
        &mut self,
        expr: &ExprRef,
    ) -> Result<Option<FieldChainResult>, String> {
        let target = match self.expr_at(expr) {
            Some(Expr::Call(fn_name, _)) => self.lookup_fn_here(None, *fn_name),
            Some(Expr::AssociatedFunctionCall(struct_name, fn_name, args))
                if self.struct_defs.contains_key(struct_name) =>
            {
                let (struct_name, fn_name, args) = (*struct_name, *fn_name, args.clone());
                let Ok(struct_id) = self.resolve_struct_instance(struct_name, None) else {
                    return Ok(None);
                };
                self.resolve_struct_method_func_id(struct_name, fn_name, struct_id, &args)?
            }
            Some(Expr::MethodCall(recv, method, args)) => {
                let (recv, method, args) = (*recv, *method, args.clone());
                self.resolve_method_target(&recv, method, &args)?.map(|(id, _)| id)
            }
            _ => None,
        };
        let Some(target) = target else {
            return Ok(None);
        };
        match self.module.function(target).return_type {
            Type::Struct(struct_id) => {
                let fields = self.allocate_struct_fields(struct_id);
                self.store_struct_value_into_fields(struct_id, &fields, expr)?;
                Ok(Some(FieldChainResult::Struct { struct_id, fields }))
            }
            Type::Tuple(tuple_id) => {
                let elements = self.allocate_tuple_elements(tuple_id)?;
                self.store_tuple_value_into_elements(&elements, expr)?;
                Ok(Some(FieldChainResult::Tuple { elements }))
            }
            _ => Ok(None),
        }
    }

    pub(super) fn lower_field_access(
        &mut self,
        obj: &ExprRef,
        field: DefaultSymbol,
    ) -> Result<Option<ValueId>, String> {
        let root = self.materialise_chain_root(obj)?;
        let out = self.lower_field_access_inner(obj, field);
        self.forget_chain_root(root);
        out
    }

    fn lower_field_access_inner(
        &mut self,
        obj: &ExprRef,
        field: DefaultSymbol,
    ) -> Result<Option<ValueId>, String> {
        if let Some((local, ty)) = self.range_bound(obj, field) {
            self.pending_struct_value = None;
            return Ok(self.emit(InstKind::LoadLocal(local), Some(ty)));
        }
        // OP-OVERLOAD-CHAIN: `(a + b).x` — the root is an overloaded
        // operator, not a binding. `resolve_field_chain` is immutable
        // by design (reads and writes share it), so it cannot
        // materialise the operator's result; do that here and read the
        // field off the locals it lands in. Before this the message
        // was "field-access chains rooted at a bare identifier", which
        // is true of the chain walker and unhelpful about the fix.
        let fields = match self.emit_overload_root(obj)? {
            Some(fields) => fields,
            None => {
                // Resolve the obj sub-expression to a
                // `FieldChainResult`; it must be a struct (we're
                // stepping into one of its fields).
                match self.resolve_field_chain(obj)? {
                    FieldChainResult::Struct { fields, .. } => fields,
                    FieldChainResult::Scalar { .. }
                    | FieldChainResult::Tuple { .. }
                    | FieldChainResult::Enum(_) => {
                        return Err("field access on a non-struct value".to_string());
                    }
                }
            }
        };
        let field_str = self
            .interner
            .resolve(field)
            .ok_or_else(|| "field name missing in interner".to_string())?
            .to_string();
        let fb = fields
            .iter()
            .find(|f| f.name == field_str)
            .ok_or_else(|| format!("struct has no field `{field_str}`"))?;
        match &fb.shape {
            FieldShape::Scalar { local, ty } => {
                self.pending_struct_value = None;
                Ok(self.emit(InstKind::LoadLocal(*local), Some(*ty)))
            }
            FieldShape::Struct { fields, .. } => {
                // Mid-chain struct value — stash for tail-position
                // implicit return, returning no SSA value because
                // the IR keeps struct values out of the value graph.
                self.pending_struct_value = Some(fields.clone());
                Ok(None)
            }
            FieldShape::Tuple { elements, .. } => {
                // Same idea for a tuple-typed struct field — stash
                // the element list as the pending tuple value so a
                // tail-position `outer.inner` chain reaches the
                // implicit-return path.
                self.pending_struct_value = None;
                self.pending_tuple_value = Some(elements.clone());
                Ok(None)
            }
            // JIT-enum-1: an enum-typed field is a compound value
            // too, so it leaves the value graph the same way and is
            // stashed for whatever consumes it (tail return, a `val`
            // binding, an argument).
            FieldShape::Enum(storage) => {
                self.pending_struct_value = None;
                self.pending_tuple_value = None;
                self.pending_enum_value = Some((**storage).clone());
                Ok(None)
            }
        }
    }

    /// "`name` (a tuple / an array / ...) cannot root a field-access
    /// chain", with an optional hint appended.
    ///
    /// Only a struct binding can, and every other binding shape said
    /// so in its own `format!` — six copies of one sentence, which is
    /// how the array arm's wording drifted from the rest.
    fn not_a_chain_root(&self, sym: DefaultSymbol, kind: &str, hint: &str) -> String {
        format!(
            "compiler MVP cannot use {kind} `{}` in a field-access chain{hint}",
            self.interner.resolve(sym).unwrap_or("?")
        )
    }

    /// Helper that walks a (possibly nested) field-access chain and
    /// returns either the leaf scalar (LocalId + Type) or the inner
    /// `FieldBinding` list of a struct sub-binding. Pure / immutable
    /// — used by both reads and writes.
    pub(super) fn resolve_field_chain(&self, expr_ref: &ExprRef) -> Result<FieldChainResult, String> {
        if let Some(result) = self.materialised_roots.get(expr_ref) {
            return Ok(result.clone());
        }
        let expr = self
            .program
            .expression
            .get(expr_ref)
            .ok_or_else(|| "field-chain expression missing".to_string())?;
        match expr {
            Expr::Identifier(sym) => match self.bindings.get(&sym) {
                Some(Binding::Scalar { local, ty }) => Ok(FieldChainResult::Scalar {
                    local: *local,
                    ty: *ty,
                }),
                Some(Binding::Struct { struct_id, fields }) => Ok(FieldChainResult::Struct {
                    struct_id: *struct_id,
                    fields: fields.clone(),
                }),
                Some(Binding::RefScalar { .. }) => {
                    Err(self.not_a_chain_root(sym, "reference scalar", ""))
                }
                Some(Binding::Tuple { .. }) => Err(self.not_a_chain_root(sym, "tuple", "")),
                // DATA-ORIENTED Phase 1: `ps.mass` *is* meaningful on
                // an array — it is the column window — but only the
                // let-binding path builds one (`soa.rs`), the same
                // rule every other compound-producing expression
                // follows here.
                Some(Binding::Array { .. }) => Err(self.not_a_chain_root(
                    sym,
                    "array",
                    ": bind the column window first (`val ms = <array>.<field>`) and pass that",
                )),
                Some(Binding::Enum { .. }) => Err(self.not_a_chain_root(sym, "enum", "")),
                Some(Binding::FunctionPtr { .. }) => {
                    Err(self.not_a_chain_root(sym, "function value", ""))
                }
                Some(Binding::DynTraitObj { .. }) => {
                    Err(self.not_a_chain_root(sym, "dyn-trait", ""))
                }
                Some(Binding::ArrayRef { .. }) => Err(self.not_a_chain_root(
                    sym,
                    "borrowed array",
                    ": index it (`t[i]`)",
                )),
                Some(Binding::Range { .. }) => Err(self.not_a_chain_root(
                    sym,
                    "range",
                    ": only `.start` and `.end` can be read from it",
                )),
                None => Err(format!(
                    "undefined identifier `{}`",
                    self.interner.resolve(sym).unwrap_or("?")
                )),
            },
            Expr::TupleAccess(inner, idx) => {
                // Phase Q2: chain may pass through a tuple element
                // before stepping back into a struct sub-binding
                // (e.g. `t.0.x` where `t.0` is a Point).
                let inner_elements = self.resolve_tuple_chain_elements(&inner)?;
                let elem = inner_elements
                    .iter()
                    .find(|e| e.index == idx)
                    .ok_or_else(|| format!("tuple has no element at index {idx}"))?;
                match &elem.shape {
                    TupleElementShape::Scalar { local, ty } => Ok(FieldChainResult::Scalar {
                        local: *local,
                        ty: *ty,
                    }),
                    TupleElementShape::Struct { struct_id, fields } => Ok(FieldChainResult::Struct {
                        struct_id: *struct_id,
                        fields: fields.clone(),
                    }),
                    TupleElementShape::Tuple { elements, .. } => Ok(FieldChainResult::Tuple {
                        elements: elements.clone(),
                    }),
                    TupleElementShape::Enum(storage) => {
                        Ok(FieldChainResult::Enum((**storage).clone()))
                    }
                }
            }
            Expr::FieldAccess(inner, field_sym) => {
                if let Some((local, ty)) = self.range_bound(&inner, field_sym) {
                    return Ok(FieldChainResult::Scalar { local, ty });
                }
                let inner_ref = self.resolve_field_chain(&inner)?;
                let fields = match inner_ref {
                    FieldChainResult::Struct { fields, .. } => fields,
                    FieldChainResult::Scalar { .. }
                    | FieldChainResult::Tuple { .. }
                    | FieldChainResult::Enum(_) => {
                        return Err("field access on a non-struct value".to_string());
                    }
                };
                let field_str = self
                    .interner
                    .resolve(field_sym)
                    .ok_or_else(|| "field name missing in interner".to_string())?
                    .to_string();
                let fb = fields
                    .iter()
                    .find(|f| f.name == field_str)
                    .ok_or_else(|| format!("struct has no field `{field_str}`"))?;
                match &fb.shape {
                    FieldShape::Scalar { local, ty } => Ok(FieldChainResult::Scalar {
                        local: *local,
                        ty: *ty,
                    }),
                    FieldShape::Struct { struct_id, fields } => Ok(FieldChainResult::Struct {
                        struct_id: *struct_id,
                        fields: fields.clone(),
                    }),
                    FieldShape::Tuple { elements, .. } => Ok(FieldChainResult::Tuple {
                        elements: elements.clone(),
                    }),
                    FieldShape::Enum(storage) => {
                        Ok(FieldChainResult::Enum((**storage).clone()))
                    }
                }
            }
            _ => Err(
                "compiler MVP only supports field-access chains rooted at a bare identifier"
                    .to_string(),
            ),
        }
    }


    /// Resolve the LocalId backing `obj.N` where `obj` is required to
    /// be a bare identifier referring to a tuple binding. Used by
    /// element-write lowering. The read side has its own helper because
    /// it returns the type alongside the local for the LoadLocal
    /// instruction's result type.
    pub(super) fn resolve_tuple_element_local(
        &self,
        obj: &ExprRef,
        index: usize,
    ) -> Result<LocalId, String> {
        let obj_expr = self
            .program
            .expression
            .get(obj)
            .ok_or_else(|| "tuple-access object missing".to_string())?;
        let obj_sym = match obj_expr {
            Expr::Identifier(sym) => sym,
            _ => {
                return Err(
                    "compiler MVP only supports tuple-element assignment on a bare identifier"
                        .to_string(),
                );
            }
        };
        let elements = match self.bindings.get(&obj_sym) {
            Some(Binding::Tuple { elements }) => elements,
            _ => {
                return Err(format!(
                    "`{}` is not a tuple value",
                    self.interner.resolve(obj_sym).unwrap_or("?")
                ));
            }
        };
        elements
            .iter()
            .find(|e| e.index == index)
            .and_then(|e| match &e.shape {
                TupleElementShape::Scalar { local, .. } => Some(*local),
                _ => None,
            })
            .ok_or_else(|| {
                format!(
                    "tuple `{}` has no scalar element at index {} (compound elements cannot be reassigned as a whole — write to inner leaves instead)",
                    self.interner.resolve(obj_sym).unwrap_or("?"),
                    index
                )
            })
    }

    /// Resolve the LocalId backing `obj.field...field = value` for
    /// any depth of chained field access. Walks through nested
    /// struct fields and returns the leaf scalar local. The leaf
    /// must be a scalar; assigning to a struct sub-binding whole
    /// is rejected (consistent with the top-level reassignment ban).
    pub(super) fn resolve_field_local(
        &self,
        obj: &ExprRef,
        field: DefaultSymbol,
    ) -> Result<LocalId, String> {
        let inner = self.resolve_field_chain(obj)?;
        let fields = match inner {
            FieldChainResult::Struct { fields, .. } => fields,
            FieldChainResult::Scalar { .. }
            | FieldChainResult::Tuple { .. }
            | FieldChainResult::Enum(_) => {
                return Err("field assignment on a non-struct value".to_string());
            }
        };
        let field_str = self
            .interner
            .resolve(field)
            .ok_or_else(|| "field name missing in interner".to_string())?
            .to_string();
        let fb = fields
            .iter()
            .find(|f| f.name == field_str)
            .ok_or_else(|| format!("struct has no field `{field_str}`"))?;
        match &fb.shape {
            FieldShape::Scalar { local, .. } => Ok(*local),
            FieldShape::Struct { .. } => Err(format!(
                "compiler MVP cannot assign whole struct to nested field `{field_str}` (assign individual leaf scalars instead)"
            )),
            FieldShape::Tuple { .. } => Err(format!(
                "compiler MVP cannot assign whole tuple to struct field `{field_str}` (assign individual elements via `obj.{field_str}.N` instead)"
            )),
            // JIT-enum-1: an enum field has no single local to store
            // into. `resolve_field_enum_storage` is the route the
            // assignment path takes instead; reaching here means the
            // caller did not try it first.
            FieldShape::Enum(_) => Err(format!(
                "internal: enum-typed field `{field_str}` must be assigned through its storage"
            )),
        }
    }

    /// JIT-enum-1: resolve `obj.field` to the field's `EnumStorage`
    /// when that field is enum-typed, and `None` for every other
    /// shape so the caller can fall back to the scalar-local path.
    /// Assignment needs this because an enum occupies a tag local
    /// plus a payload slot per variant element, not one local.
    pub(super) fn resolve_field_enum_storage(
        &self,
        obj: &ExprRef,
        field: DefaultSymbol,
    ) -> Option<EnumStorage> {
        let FieldChainResult::Struct { fields, .. } = self.resolve_field_chain(obj).ok()? else {
            return None;
        };
        let field_str = self.interner.resolve(field)?;
        match &fields.iter().find(|f| f.name == field_str)?.shape {
            FieldShape::Enum(storage) => Some((**storage).clone()),
            _ => None,
        }
    }

    /// DATA-ORIENTED Phase 0: resolve a field / tuple access chain
    /// rooted at an array element (`ps[i].x`, `ps[i].pos.y`,
    /// `ts[i].0.x`) down to `(array binding, index expression, leaf
    /// index, leaf type)`. `Ok(None)` when the expression is not
    /// that shape — the regular struct-binding paths take over — so
    /// callers can use this as a try-first probe. The chain must
    /// land on a *scalar* leaf: a compound stopover keeps the
    /// pending-compound channel shape (`val p = ps[i]` then `p.x`).
    pub(super) fn resolve_array_element_leaf(
        &self,
        expr: &ExprRef,
    ) -> Result<Option<ArrayElementLeaf>, String> {
        Ok(self.resolve_array_element_place(expr)?.filter(|info| info.leaf_ty.is_scalar()))
    }

    /// [`Self::resolve_array_element_leaf`] without the scalar filter:
    /// a chain that stops at a compound (`hs[i].e`, `hs[i]` itself)
    /// comes back with that compound type and its first leaf.
    fn resolve_array_element_place(
        &self,
        expr: &ExprRef,
    ) -> Result<Option<ArrayElementLeaf>, String> {
        // Collect the steps outside-in, then walk them innermost
        // first against the element type.
        let mut steps: Vec<AccessStep> = Vec::new();
        let mut cursor = *expr;
        let index_ref;
        let arr_sym;
        loop {
            let e = self
                .program
                .expression
                .get(&cursor)
                .ok_or_else(|| "field-chain expression missing".to_string())?;
            match e {
                Expr::FieldAccess(inner, field) => {
                    steps.push(AccessStep::Field(field));
                    cursor = inner;
                }
                Expr::TupleAccess(inner, idx) => {
                    steps.push(AccessStep::TupleIdx(idx));
                    cursor = inner;
                }
                Expr::SliceAccess(obj, info) => {
                    if !matches!(info.slice_type, frontend::ast::SliceType::SingleElement) {
                        return Ok(None);
                    }
                    let Some(index) = info.start else {
                        return Ok(None);
                    };
                    let Some(Expr::Identifier(sym)) =
                        self.expr_at(&obj)
                    else {
                        return Ok(None);
                    };
                    index_ref = index;
                    arr_sym = sym;
                    break;
                }
                _ => return Ok(None),
            }
        }
        let Some(Binding::Array { element_ty, .. }) = self.bindings.get(arr_sym).cloned() else {
            return Ok(None);
        };
        // A scalar element has no fields to name; leave it to the
        // slice-access path (which also produces the right error for
        // `flags[i].x`-style mistakes).
        if !matches!(element_ty, Type::Struct(_) | Type::Tuple(_)) {
            return Ok(None);
        }
        let (leaf, leaf_ty) = match resolve_leaf_path(
            self.module,
            element_ty,
            steps.iter().rev().copied(),
            self.interner,
        )? {
            Some(pair) => pair,
            None => return Ok(None),
        };
        Ok(Some(ArrayElementLeaf {
            arr_sym: *arr_sym,
            index_ref,
            leaf,
            leaf_ty,
        }))
    }

    /// The guarded, lowered element index for an array-element leaf
    /// access — shared by the read and write shortcuts. Returns
    /// `(runtime index value, const-folded index if it folded)`.
    fn lower_array_element_index(
        &mut self,
        info: &ArrayElementLeaf,
        length: usize,
    ) -> Result<(ValueId, Option<usize>), String> {
        match self.resolve_const_index(&info.index_ref, length) {
            super::array_access::ConstIndex::Valid(i) => {
                let idx_v = self.emit_u64(i as u64);
                Ok((idx_v, Some(i)))
            }
            super::array_access::ConstIndex::OutOfBounds => {
                Err(format!("array index out of bounds (length {length})"))
            }
            super::array_access::ConstIndex::NotConstant => {
                let raw_idx = self
                    .lower_expr(&info.index_ref)?
                    .ok_or_else(|| "array index produced no value".to_string())?;
                let idx_ty = self.value_scalar(&info.index_ref).unwrap_or(Type::U64);
                let idx_v = self.emit_index_guard(&info.index_ref, raw_idx, idx_ty, length)?;
                Ok((idx_v, None))
            }
        }
    }

    /// `ps[i].f` read — one `ArrayLoad` of the named leaf, honouring
    /// the binding's layout. This is DATA-ORIENTED's single-column
    /// shortcut and the reason SoA pays: a loop over one field
    /// touches one column instead of materialising every leaf of
    /// every element. `Ok(None)` when the expression is not an
    /// array-element leaf chain.
    /// CONST-ARRAY: `TABLE[i].x` / `TABLE[i].0` on a struct / tuple
    /// `const` table -- one read of that leaf out of the read-only
    /// bytes, at the element's offset plus the leaf's.
    pub(super) fn try_lower_const_table_leaf(
        &mut self,
        expr: &ExprRef,
    ) -> Result<Option<Option<ValueId>>, String> {
        let mut steps: Vec<AccessStep> = Vec::new();
        let mut cursor = *expr;
        let (index_ref, arr_sym, slice_ref) = loop {
            match self.expr_at(&cursor) {
                Some(Expr::FieldAccess(inner, field)) => {
                    steps.push(AccessStep::Field(*field));
                    cursor = *inner;
                }
                Some(Expr::TupleAccess(inner, idx)) => {
                    steps.push(AccessStep::TupleIdx(*idx));
                    cursor = *inner;
                }
                Some(Expr::SliceAccess(obj, info))
                    if matches!(info.slice_type, frontend::ast::SliceType::SingleElement) =>
                {
                    let (Some(index), Some(Expr::Identifier(sym))) =
                        (info.start, self.expr_at(obj))
                    else {
                        return Ok(None);
                    };
                    break (index, sym, cursor);
                }
                _ => return Ok(None),
            }
        };
        let Some((elem_ty, size, bytes, length)) = self.const_table_layout(*arr_sym)? else {
            return Ok(None);
        };
        let Some((leaf, leaf_ty)) =
            resolve_leaf_path(self.module, elem_ty, steps.iter().rev().copied(), self.interner)?
        else {
            return Ok(None);
        };
        if !leaf_ty.is_scalar() {
            return Ok(None);
        }
        let leaves = self
            .compute_leaf_layout(elem_ty)
            .ok_or_else(|| "compiler MVP cannot lay out a const table element".to_string())?;
        let leaf_offset = leaves[leaf].0;
        // The bounds check belongs to `T[i]`, not to the whole chain --
        // the position every other lane reports it at.
        let outer = self.current_expr.replace(slice_ref);
        let element = self.const_table_element(bytes, size, length, &index_ref);
        self.current_expr = outer;
        let (base, offset) = element?;
        let leaf_off_v = self.emit_u64(leaf_offset);
        let at = self
            .emit(
                InstKind::BinOp { op: crate::ir::BinOp::Add, lhs: offset, rhs: leaf_off_v },
                Some(Type::U64),
            )
            .expect("BinOp returns a value");
        Ok(Some(self.emit(
            InstKind::PtrRead { ptr: base, offset: at, elem_ty: leaf_ty },
            Some(leaf_ty),
        )))
    }

    pub(super) fn try_lower_array_element_leaf(
        &mut self,
        expr: &ExprRef,
    ) -> Result<Option<Option<ValueId>>, String> {
        let Some(info) = self.resolve_array_element_leaf(expr)? else {
            return Ok(None);
        };
        self.emit_array_element_leaf_load(&info)
    }

    /// The load half of the shortcut, split out so the write path
    /// lowers the *same* leaf index (identical guard, identical
    /// fold) instead of a second implementation drifting.
    fn emit_array_element_leaf_load(
        &mut self,
        info: &ArrayElementLeaf,
    ) -> Result<Option<Option<ValueId>>, String> {
        let Some(Binding::Array { length, storage, .. }) =
            self.bindings.get(&info.arr_sym).cloned()
        else {
            return Ok(None);
        };
        let (idx_v, const_i) = self.lower_array_element_index(info, length)?;
        let (slot, leaf_idx_v) = self.array_leaf_slot(info, &storage, idx_v, const_i);
        let v = self
            .emit(
                InstKind::ArrayLoad {
                    slot,
                    index: leaf_idx_v,
                    elem_ty: info.leaf_ty,
                },
                Some(info.leaf_ty),
            )
            .expect("ArrayLoad returns");
        // A scalar value leaves the pending-compound channels, same
        // as the scalar paths in `lower_field_access`.
        self.pending_struct_value = None;
        self.pending_tuple_value = None;
        Ok(Some(Some(v)))
    }

    /// The slot and leaf index of `info`'s leaf in element `idx_v`
    /// (`const_i` when the index folded). AoS: the flat leaf index
    /// `i * unit + offsets[leaf]`, folded when the element index
    /// folded. SoA: the leaf's own column slot at the element index —
    /// no arithmetic.
    fn array_leaf_slot(
        &mut self,
        info: &ArrayElementLeaf,
        storage: &super::bindings::ArrayStorage,
        idx_v: ValueId,
        const_i: Option<usize>,
    ) -> (crate::ir::ArraySlotId, ValueId) {
        match storage {
            super::bindings::ArrayStorage::Columns(cols) => (cols[info.leaf], idx_v),
            super::bindings::ArrayStorage::Interleaved(slot) => {
                // NUM-W-AOT-pack Phase 3: `unit` steps per element,
                // the leaf `offsets[leaf]` steps in (bytes for a
                // packed compound slot).
                let (unit, offsets) = self.interleaved_units(*slot);
                let leaf_idx_v = match const_i {
                    Some(i) => self.emit_u64(i as u64 * unit + offsets[info.leaf]),
                    None => {
                        let base_v = {
                            let leaf_count_v = self.emit_u64(unit);
                            self.emit(
                                InstKind::BinOp {
                                    op: BinOp::Mul,
                                    lhs: idx_v,
                                    rhs: leaf_count_v,
                                },
                                Some(Type::U64),
                            )
                            .expect("imul returns")
                        };
                        let off_v = self.emit_u64(offsets[info.leaf]);
                        self.emit(
                            InstKind::BinOp {
                                op: BinOp::Add,
                                lhs: base_v,
                                rhs: off_v,
                            },
                            Some(Type::U64),
                        )
                        .expect("iadd returns")
                    }
                };
                (*slot, leaf_idx_v)
            }
        }
    }

    /// `ps[i].f = v` write — the store half of the shortcut: one
    /// `ArrayStore` of the named leaf. `Ok(None)` when the lhs is
    /// not an array-element leaf chain. Yields the stored value so
    /// assignment-as-expression keeps its meaning.
    pub(super) fn try_lower_array_element_leaf_store(
        &mut self,
        lhs: &ExprRef,
        rhs: &ExprRef,
    ) -> Result<Option<Option<ValueId>>, String> {
        let Some(info) = self.resolve_array_element_place(lhs)? else {
            return Ok(None);
        };
        let Some(Binding::Array { length, storage, .. }) =
            self.bindings.get(&info.arr_sym).cloned()
        else {
            return Ok(None);
        };
        if !info.leaf_ty.is_scalar() {
            // COMPOUND-CALL-EXPR-POS: `hs[i].e = E::B` -- the value is
            // built in scratch first (so a right side reading the
            // place sees the old value), then stored over the place's
            // leaves.
            let (scratch, leaves) = self.allocate_place_scratch(info.leaf_ty)?;
            self.lower_into_place_scratch(rhs, &scratch)?;
            let (idx_v, const_i) = self.lower_array_element_index(&info, length)?;
            for (k, (local, ty)) in leaves.into_iter().enumerate() {
                let leaf = ArrayElementLeaf { leaf: info.leaf + k, leaf_ty: ty, ..info };
                let v = self
                    .emit(InstKind::LoadLocal(local), Some(ty))
                    .expect("LoadLocal returns a value");
                let (slot, index) = self.array_leaf_slot(&leaf, &storage, idx_v, const_i);
                self.emit(InstKind::ArrayStore { slot, index, value: v, elem_ty: ty }, None);
            }
            return Ok(Some(None));
        }
        let (idx_v, const_i) = self.lower_array_element_index(&info, length)?;
        let v = self
            .lower_expr(rhs)?
            .ok_or_else(|| "field assignment rhs produced no value".to_string())?;
        let (slot, leaf_idx_v) = self.array_leaf_slot(&info, &storage, idx_v, const_i);
        self.emit(
            InstKind::ArrayStore {
                slot,
                index: leaf_idx_v,
                value: v,
                elem_ty: info.leaf_ty,
            },
            None,
        );
        Ok(Some(Some(v)))
    }

    /// COMPOUND-CALL-EXPR-POS: a chain rooted at an array element that
    /// stops at a compound (`hs[i].e`, `hs[i].p`) -- load just that
    /// compound's leaves into fresh storage, the way a call root is
    /// materialised. `Ok(None)` for any other expression.
    fn materialise_array_element_place(
        &mut self,
        expr: &ExprRef,
    ) -> Result<Option<FieldChainResult>, String> {
        let Some(info) = self.resolve_array_element_place(expr)? else {
            return Ok(None);
        };
        if info.leaf_ty.is_scalar() {
            return Ok(None);
        }
        let Some(Binding::Array { length, storage, .. }) =
            self.bindings.get(&info.arr_sym).cloned()
        else {
            return Ok(None);
        };
        let (scratch, leaves) = self.allocate_place_scratch(info.leaf_ty)?;
        let (idx_v, const_i) = self.lower_array_element_index(&info, length)?;
        for (k, (local, ty)) in leaves.into_iter().enumerate() {
            let leaf = ArrayElementLeaf { leaf: info.leaf + k, leaf_ty: ty, ..info };
            let (slot, index) = self.array_leaf_slot(&leaf, &storage, idx_v, const_i);
            let v = self
                .emit(InstKind::ArrayLoad { slot, index, elem_ty: ty }, Some(ty))
                .expect("ArrayLoad returns");
            self.emit(InstKind::StoreLocal { dst: local, src: v }, None);
        }
        Ok(Some(scratch))
    }

    /// ARRAY-ELEM-ALIAS: `obj` is an array element (`ps[i]`) a
    /// `&mut self` method is called on. Loads the element into scratch
    /// (registered as the call's materialised root) and returns what
    /// [`Self::store_element_receiver_back`] needs to write it back.
    /// The index is evaluated once, here, and kept in a local.
    pub(super) fn element_receiver_for_mut_method(
        &mut self,
        obj: &ExprRef,
        method: DefaultSymbol,
    ) -> Result<Option<ElementReceiver>, String> {
        if self.materialised_roots.contains_key(obj) {
            return Ok(None);
        }
        let Some(info) = self.resolve_array_element_place(obj)? else {
            return Ok(None);
        };
        let target_sym = match info.leaf_ty {
            Type::Struct(id) => self.module.struct_def(id).base_name,
            Type::Enum(id) => self.module.enum_def(id).base_name,
            _ => return Ok(None),
        };
        let self_is_mut = super::method_registry::lookup_method_template(self.method_registry, target_sym, method, &[])
            .is_some_and(|m| m.self_is_mut && m.has_self_param);
        if !self_is_mut {
            return Ok(None);
        }
        let Some(Binding::Array { length, storage, .. }) = self.bindings.get(&info.arr_sym).cloned() else {
            return Ok(None);
        };
        let (scratch, leaves) = self.allocate_place_scratch(info.leaf_ty)?;
        let (idx_v, const_i) = self.lower_array_element_index(&info, length)?;
        let idx_local = match const_i {
            Some(_) => None,
            None => {
                let local = self.module.function_mut(self.func_id).add_local(Type::U64);
                self.emit(InstKind::StoreLocal { dst: local, src: idx_v }, None);
                Some(local)
            }
        };
        for (k, (local, ty)) in leaves.iter().enumerate() {
            let leaf = ArrayElementLeaf { leaf: info.leaf + k, leaf_ty: *ty, ..info };
            let (slot, index) = self.array_leaf_slot(&leaf, &storage, idx_v, const_i);
            let v = self.emit(InstKind::ArrayLoad { slot, index, elem_ty: *ty }, Some(*ty)).expect("ArrayLoad returns");
            self.emit(InstKind::StoreLocal { dst: *local, src: v }, None);
        }
        self.materialised_roots.insert(*obj, scratch);
        Ok(Some(ElementReceiver { info, storage, const_i, idx_local, leaves }))
    }

    /// Store the scratch an element receiver ran on back into the element.
    pub(super) fn store_element_receiver_back(&mut self, e: ElementReceiver) {
        let idx_v = match (e.const_i, e.idx_local) {
            (Some(i), _) => self.emit_u64(i as u64),
            (None, Some(local)) => self.emit(InstKind::LoadLocal(local), Some(Type::U64)).expect("LoadLocal returns a value"),
            (None, None) => return,
        };
        for (k, (local, ty)) in e.leaves.into_iter().enumerate() {
            let leaf = ArrayElementLeaf { leaf: e.info.leaf + k, leaf_ty: ty, ..e.info };
            let v = self.emit(InstKind::LoadLocal(local), Some(ty)).expect("LoadLocal returns a value");
            let (slot, index) = self.array_leaf_slot(&leaf, &e.storage, idx_v, e.const_i);
            self.emit(InstKind::ArrayStore { slot, index, value: v, elem_ty: ty }, None);
        }
    }

    /// Fresh storage for a compound of type `ty`, and its leaves in the
    /// order an array element lays them out.
    fn allocate_place_scratch(
        &mut self,
        ty: Type,
    ) -> Result<(FieldChainResult, Vec<(LocalId, Type)>), String> {
        use super::bindings::{
            flatten_enum_storage_locals, flatten_struct_locals, flatten_tuple_element_locals,
        };
        Ok(match ty {
            Type::Struct(struct_id) => {
                let fields = self.allocate_struct_fields(struct_id);
                let leaves = flatten_struct_locals(&fields);
                (FieldChainResult::Struct { struct_id, fields }, leaves)
            }
            Type::Tuple(tuple_id) => {
                let elements = self.allocate_tuple_elements(tuple_id)?;
                let leaves = flatten_tuple_element_locals(&elements);
                (FieldChainResult::Tuple { elements }, leaves)
            }
            Type::Enum(enum_id) => {
                let storage = self.allocate_enum_storage(enum_id);
                let leaves = flatten_enum_storage_locals(&storage);
                (FieldChainResult::Enum(storage), leaves)
            }
            _ => return Err("array element place is not a compound".to_string()),
        })
    }

    fn lower_into_place_scratch(
        &mut self,
        value: &ExprRef,
        scratch: &FieldChainResult,
    ) -> Result<(), String> {
        match scratch {
            FieldChainResult::Struct { struct_id, fields } => {
                self.lower_into_struct_fields(value, *struct_id, fields)
            }
            FieldChainResult::Tuple { elements } => self.lower_into_tuple_elements(value, elements),
            FieldChainResult::Enum(storage) => self.lower_into_enum_storage(value, storage),
            FieldChainResult::Scalar { .. } => Err("array element place is not a compound".to_string()),
        }
    }
}
