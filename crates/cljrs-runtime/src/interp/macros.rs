//! Macro expansion pipeline.

use crate::builtins::form::{expand_anon_fn, form_to_value, resolve_auto_forms};
use cljrs_reader::Form;
use cljrs_reader::form::FormKind;
use cljrs_types::span::Span;
use cljrs_value::{Symbol, Value};
use std::collections::HashMap;
use std::sync::Arc;

use crate::env::dynamics;
use crate::env::env::Env;
use crate::env::error::{EvalError, EvalResult};

fn with_expansion_reads(body: impl FnOnce() -> EvalResult<Form>) -> EvalResult<Form> {
    #[cfg(feature = "no-gc")]
    let scratch = if !cljrs_gc::region::ReadScope::is_active()
        && !cljrs_gc::alloc_ctx::invocation_is_active()
    {
        Some(cljrs_gc::alloc_ctx::ScratchGuard::new())
    } else {
        None
    };
    let result = body();
    #[cfg(feature = "no-gc")]
    if let Some(mut scratch) = scratch {
        scratch.pop_for_return();
        return match result {
            Ok(form) => Ok(form),
            Err(error) => match crate::interp::eval::publish_result(Err(error), None) {
                Err(error) => Err(error),
                Ok(_) => unreachable!(),
            },
        };
    }
    result
}

/// Expand a form once, owning borrowed values until the returned form is built.
pub fn macroexpand_1(form: &Form, env: &mut Env) -> EvalResult<Form> {
    with_expansion_reads(|| macroexpand_1_in(form, env, Locals::Frames))
}

// ── Constructor sugar ─────────────────────────────────────────────────────────

/// Rewrite the constructor spellings of a call, shared by every tier:
///
/// - `(Name. args…)` becomes `(clojure.core/new Name args…)`, unless `Name.`
///   is itself a local or a var;
/// - a class-style type name, `my.ns.Name`, in either spelling becomes the
///   symbol `my.ns/Name` that resolves to the type.
///
/// This is the evaluators' entry point: an unknown type is still rewritten, so
/// that it is reported as one.
pub fn rewrite_constructor(head: &Form, args: &[Form], env: &Env) -> Option<(Form, Vec<Form>)> {
    rewrite_constructor_in(head, args, env, Locals::Frames, false)
}

/// [`rewrite_constructor`] for a call that stands inside `locals`. With
/// `known_type_only`, `Name.` is rewritten only when `Name` already names a
/// type: expansion ahead of evaluation (IR, AOT) cannot see a `Name.` var that
/// will be defined later.
fn rewrite_constructor_in(
    head: &Form,
    args: &[Form],
    env: &Env,
    locals: Locals,
    known_type_only: bool,
) -> Option<(Form, Vec<Form>)> {
    let FormKind::Symbol(name) = &head.kind else {
        return None;
    };
    if name == "new" || name == "clojure.core/new" {
        let first = args.first()?;
        let FormKind::Symbol(class) = &first.kind else {
            return None;
        };
        let mut args = args.to_vec();
        args[0].kind = FormKind::Symbol(class_name_var(env, class, locals)?);
        return Some((head.clone(), args));
    }

    let class = name.strip_suffix('.')?;
    if class.is_empty()
        || class.ends_with('.')
        || class.starts_with('.')
        || locals.binds(name, env)
        || lookup_symbol(env, name).is_some()
    {
        return None;
    }
    let resolved = class_name_var(env, class, locals);
    if known_type_only
        && resolved.is_none()
        && !crate::interp::eval::is_jvm_class_name(class)
        && !matches!(lookup_symbol(env, class), Some(Value::Symbol(_)))
    {
        return None;
    }
    let mut new_args = Vec::with_capacity(args.len() + 1);
    new_args.push(Form::new(
        FormKind::Symbol(resolved.unwrap_or_else(|| class.to_string())),
        head.span.clone(),
    ));
    new_args.extend_from_slice(args);
    let new_head = Form::new(
        FormKind::Symbol("clojure.core/new".to_string()),
        head.span.clone(),
    );
    Some((new_head, new_args))
}

fn lookup_symbol(env: &Env, sym: &str) -> Option<Value> {
    let parsed = Symbol::parse(sym);
    let ns = env.resolve_ns_or_current(parsed.namespace.as_deref());
    env.globals.lookup_in_ns(&ns, parsed.name.as_ref())
}

/// `my.ns/Name` for a class-style type name `my.ns.Name` (with `_` also read
/// as `-`, the JVM's package spelling) that does not resolve as written.
fn class_name_var(env: &Env, class: &str, locals: Locals) -> Option<String> {
    if class.contains('/') || locals.binds(class, env) || lookup_symbol(env, class).is_some() {
        return None;
    }
    let (pkg, name) = class.rsplit_once('.')?;
    [pkg.to_string(), pkg.replace('_', "-")]
        .into_iter()
        .find(|ns| {
            let tag = format!("{ns}.{name}");
            matches!(
                env.globals.lookup_in_ns(ns, name),
                Some(Value::Symbol(s)) if s.get().full_name() == tag
            )
        })
        .map(|ns| format!("{ns}/{name}"))
}

/// The expansion of constructor sugar at the head of `form`, if it has any.
fn expand_constructor(form: &Form, env: &Env, locals: Locals) -> Option<Form> {
    let FormKind::List(parts) = &form.kind else {
        return None;
    };
    let (head, args) = parts.split_first()?;
    let (head, args) = rewrite_constructor_in(head, args, env, locals, true)?;
    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push(head);
    parts.extend(args);
    Some(Form::new(FormKind::List(parts), form.span.clone()))
}

/// Expand a form one step.  Returns the same form if it is not a macro call.
fn macroexpand_1_in(form: &Form, env: &mut Env, locals: Locals) -> EvalResult<Form> {
    // Only expand list forms whose head is a macro symbol.
    if let FormKind::List(parts) = &form.kind
        && let Some(FormKind::Symbol(s)) = parts.first().map(|f| &f.kind)
        && let Some(macro_fn) = resolve_macro(s, env, locals)
    {
        // Resolve ::keywords using the caller's namespace before the macro sees
        // them.  In Clojure, ::kw is resolved at READ time; since cljrs keeps
        // AutoKeyword forms in the AST until eval, we resolve them here — the
        // last point at which env.current_ns reflects the call site.
        let resolved = resolve_auto_forms(form, env)?;
        let parts = if let FormKind::List(p) = &resolved.kind {
            p
        } else {
            unreachable!()
        };

        // Build &env value (local bindings as a map — empty at top level), and
        // only for a macro whose body mentions `&env`; see `macro_apply`.
        let env_val = if macro_fn.macro_uses_env {
            let (names, vals) = env.all_local_bindings();
            let mut m = cljrs_value::MapValue::empty();
            for (name, val) in names.iter().zip(vals.iter()) {
                m = m.assoc(Value::symbol(Symbol::simple(name.as_ref())), val.clone());
            }
            Value::Map(m)
        } else {
            Value::Map(cljrs_value::MapValue::empty())
        };

        // `&form` is the whole call as a list and the macro's arguments are
        // that same list's tail, so convert each part once and share the
        // values between the two rather than converting every argument
        // subtree a second time. A macro body is often the largest thing in
        // the call, and `macroexpand` runs this to a fixed point.
        //
        // A `#?@` splice among the parts is the one case where the two
        // sequences genuinely differ: spliced into the list it contributes
        // its elements to the enclosing sequence, while in an argument
        // position it has no siblings and `form_to_value` rejects it. That
        // case keeps the original two-pass conversion.
        let spliced = parts
            .iter()
            .any(|f| matches!(f.kind, FormKind::ReaderCond { .. }));
        let (form_val, arg_vals) = if spliced {
            // Expand the sibling list before converting arguments. A #?@ splice
            // has no standalone value, but its selected members do.
            let selected = crate::builtins::form::expand_reader_conds(parts);
            let mut vals = Vec::with_capacity(selected.len());
            for p in &selected {
                vals.push(form_to_value(p)?);
            }
            let form_val = crate::builtins::form::values_to_list(vals.iter().cloned());
            let arg_vals = vals.split_off(1);
            (form_val, arg_vals)
        } else {
            let mut vals = Vec::with_capacity(parts.len());
            for p in parts.iter() {
                vals.push(form_to_value(p)?);
            }
            let form_val = crate::builtins::form::values_to_list(vals.iter().cloned());
            let arg_vals = vals.split_off(1);
            (form_val, arg_vals)
        };

        let mut args = Vec::with_capacity(arg_vals.len() + 2);
        args.push(form_val);
        args.push(env_val);
        args.extend(arg_vals);
        let expanded = {
            let _ns = bind_use_site_ns(env);
            crate::interp::apply::call_cljrs_fn(&macro_fn, &args, env)?
        };
        let dummy = Span::new(Arc::new("<macro>".to_string()), 0, 0, 1, 1);
        return value_to_form(&expanded, dummy);
    }
    Ok(expand_constructor(form, env, locals).unwrap_or_else(|| form.clone()))
}

/// Fully expand a form until the head is no longer a macro.
pub fn macroexpand(form: &Form, env: &mut Env) -> EvalResult<Form> {
    with_expansion_reads(|| macroexpand_in(form, env, Locals::Frames))
}

fn macroexpand_in(form: &Form, env: &mut Env, locals: Locals) -> EvalResult<Form> {
    let mut current = form.clone();
    loop {
        // `macroexpand_1` returns an unchanged clone for non-macro forms.  Do
        // not use structural equality to discover that case: IEEE NaN is not
        // equal to itself, so a form containing `##NaN` would otherwise make
        // this fixed-point loop run forever.
        let is_macro_call = matches!(
            &current.kind,
            FormKind::List(parts)
                if matches!(parts.first().map(|f| &f.kind), Some(FormKind::Symbol(s)) if resolve_macro(s, env, locals).is_some())
        );
        if !is_macro_call && expand_constructor(&current, env, locals).is_none() {
            return Ok(current);
        }

        let expanded = macroexpand_1_in(&current, env, locals)?;
        if expanded == current {
            return Ok(current);
        }
        current = expanded;
    }
}

/// Recursively macro-expand all forms in a tree.
///
/// First expands the top-level form, then walks into sub-forms.
/// Special forms like `quote` are not walked into.
///
/// The form is taken to stand at the top level: the only locals that shadow
/// a macro in it are the ones its own binding forms introduce. `env`'s frames
/// are not consulted, since they are not the form's lexical scope.
pub fn macroexpand_all(form: &Form, env: &mut Env) -> EvalResult<Form> {
    macroexpand_all_in(form, env, &[])
}

/// [`macroexpand_all`] for a form that stands inside the bindings `locals`,
/// such as the body of a function with those parameters.
pub fn macroexpand_all_in(form: &Form, env: &mut Env, locals: &[Arc<str>]) -> EvalResult<Form> {
    with_expansion_reads(|| expand_all(form, env, &mut locals.to_vec()))
}

/// Expand `form` and its sub-forms; `scope` holds the locals in scope at
/// `form` and is left as it was found.
fn expand_all(form: &Form, env: &mut Env, scope: &mut Vec<Arc<str>>) -> EvalResult<Form> {
    // First, expand the top level.
    let expanded = macroexpand_in(form, env, Locals::Lexical(scope))?;

    let span = expanded.span.clone();
    let kind = match &expanded.kind {
        // Reader anonymous functions must become fn* before IR/AOT lowering.
        // Recurse into the expansion so macros in its body are expanded too;
        // quote boundaries are preserved by the ordinary walk below.
        FormKind::AnonFn(body) => {
            return expand_all(&expand_anon_fn(body, span), env, scope);
        }
        FormKind::List(parts) if !parts.is_empty() => {
            // Check if the head is a special form that shouldn't be walked.
            let head_name = match &parts[0].kind {
                FormKind::Symbol(s) => Some(s.as_str()),
                _ => None,
            };
            // Each binding form below puts its names in scope for the forms
            // they are visible to, and takes them out again when it ends.
            let outer = scope.len();
            let mut new_parts = vec![parts[0].clone()];
            match head_name {
                // quote: don't expand inside quoted forms
                Some("quote") => return Ok(expanded),
                // (fn name? [params] body...) or (fn name? ([params] body...) ...),
                // and the `def` forms that take the same tail.
                Some("fn*" | "fn" | "defn" | "defn-" | "defmacro") => {
                    expand_fn_tail(&parts[1..], env, scope, &mut new_parts)?;
                }
                // Each binding's value sees the names bound before it; the
                // body sees them all.
                Some("let*" | "let" | "loop*" | "loop") => {
                    if let Some(bindings) = parts.get(1) {
                        if let FormKind::Vector(pairs) = &bindings.kind {
                            let mut new_pairs = Vec::with_capacity(pairs.len());
                            for pair in pairs.chunks(2) {
                                let value = match pair.get(1) {
                                    Some(v) => Some(expand_all(v, env, scope)?),
                                    None => None,
                                };
                                new_pairs.push(expand_all(&pair[0], env, scope)?);
                                new_pairs.extend(value);
                                binding_names(&pair[0], scope);
                            }
                            new_parts.push(Form::new(
                                FormKind::Vector(new_pairs),
                                bindings.span.clone(),
                            ));
                        } else {
                            new_parts.push(bindings.clone());
                        }
                        for p in &parts[2..] {
                            new_parts.push(expand_all(p, env, scope)?);
                        }
                    }
                }
                // (letfn [(name [params] body...) ...] body...): every name is
                // in scope in every function, and in the body.
                Some("letfn") => {
                    if let Some(specs) = parts.get(1) {
                        if let FormKind::Vector(fns) = &specs.kind {
                            scope.extend(fns.iter().filter_map(|f| match &f.kind {
                                FormKind::List(spec) => {
                                    spec.first().and_then(Form::as_symbol).map(Arc::from)
                                }
                                _ => None,
                            }));
                            let mut new_fns = Vec::with_capacity(fns.len());
                            for f in fns {
                                match &f.kind {
                                    FormKind::List(spec) if !spec.is_empty() => {
                                        let mut new_spec = vec![spec[0].clone()];
                                        expand_fn_tail(&spec[1..], env, scope, &mut new_spec)?;
                                        new_fns.push(Form::new(
                                            FormKind::List(new_spec),
                                            f.span.clone(),
                                        ));
                                    }
                                    _ => new_fns.push(f.clone()),
                                }
                            }
                            new_parts
                                .push(Form::new(FormKind::Vector(new_fns), specs.span.clone()));
                        } else {
                            new_parts.push(specs.clone());
                        }
                        for p in &parts[2..] {
                            new_parts.push(expand_all(p, env, scope)?);
                        }
                    }
                }
                // (catch Type name body...)
                Some("catch") if parts.len() > 2 => {
                    new_parts.extend([parts[1].clone(), parts[2].clone()]);
                    binding_names(&parts[2], scope);
                    for p in &parts[3..] {
                        new_parts.push(expand_all(p, env, scope)?);
                    }
                }
                _ => {
                    // Generic: expand all sub-forms
                    new_parts.clear();
                    for p in parts {
                        new_parts.push(expand_all(p, env, scope)?);
                    }
                }
            }
            scope.truncate(outer);
            FormKind::List(new_parts)
        }
        FormKind::Vector(items) => {
            let new_items = items
                .iter()
                .map(|i| expand_all(i, env, scope))
                .collect::<EvalResult<Vec<_>>>()?;
            FormKind::Vector(new_items)
        }
        FormKind::Map(items) => {
            let new_items = items
                .iter()
                .map(|i| expand_all(i, env, scope))
                .collect::<EvalResult<Vec<_>>>()?;
            FormKind::Map(new_items)
        }
        FormKind::Set(items) => {
            let new_items = items
                .iter()
                .map(|i| expand_all(i, env, scope))
                .collect::<EvalResult<Vec<_>>>()?;
            FormKind::Set(new_items)
        }
        // Reader dereference evaluates its operand, so nested macros must
        // expand before IR/AOT lowering just as in an explicit deref call.
        FormKind::Deref(inner) => FormKind::Deref(Box::new(expand_all(inner, env, scope)?)),
        // Atoms, keywords, strings, etc. — no sub-forms.
        _ => return Ok(expanded),
    };
    Ok(Form::new(kind, span))
}

/// Expand what follows the head of a `fn`: an optional name, then one arity
/// written `[params] body...` or several written `([params] body...)`. A
/// docstring or attribute map among them (`defn`) is expanded as data.
fn expand_fn_tail(
    tail: &[Form],
    env: &mut Env,
    scope: &mut Vec<Arc<str>>,
    out: &mut Vec<Form>,
) -> EvalResult<()> {
    for (i, part) in tail.iter().enumerate() {
        match &part.unmeta().kind {
            // The function's own name, which its bodies can call.
            FormKind::Symbol(name) => {
                scope.push(Arc::from(name.as_str()));
                out.push(part.clone());
            }
            FormKind::Vector(_) => return expand_arity(&tail[i..], env, scope, out),
            FormKind::List(arity)
                if matches!(
                    arity.first().map(|f| &f.unmeta().kind),
                    Some(FormKind::Vector(_))
                ) =>
            {
                let mut new_arity = Vec::with_capacity(arity.len());
                expand_arity(arity, env, scope, &mut new_arity)?;
                out.push(Form::new(FormKind::List(new_arity), part.span.clone()));
            }
            _ => out.push(expand_all(part, env, scope)?),
        }
    }
    Ok(())
}

/// Expand one arity, `arity[0]` being its parameter vector: the parameters
/// are in scope in the body and nowhere else.
fn expand_arity(
    arity: &[Form],
    env: &mut Env,
    scope: &mut Vec<Arc<str>>,
    out: &mut Vec<Form>,
) -> EvalResult<()> {
    let outer = scope.len();
    out.push(expand_all(&arity[0], env, scope)?);
    binding_names(&arity[0], scope);
    for p in &arity[1..] {
        out.push(expand_all(p, env, scope)?);
    }
    scope.truncate(outer);
    Ok(())
}

/// Append the names a binding form introduces: a symbol, or every symbol a
/// destructuring pattern binds (`[a & more :as all]`, `{a :a :keys [b]
/// :as m}`). The default expressions under `:or` bind nothing.
pub fn binding_names(pattern: &Form, out: &mut Vec<Arc<str>>) {
    // `:keys [ns/a]` and `:keys [:ns/a]` both bind `a`.
    let local = |s: &str| Arc::from(s.rsplit('/').next().unwrap_or(s));
    match &pattern.unmeta().kind {
        FormKind::Symbol(s) if s != "&" => out.push(local(s)),
        FormKind::Vector(items) => items.iter().for_each(|i| binding_names(i, out)),
        FormKind::Map(items) => {
            for pair in items.chunks(2) {
                let [key, value] = pair else { continue };
                match key.as_keyword().map(|k| k.rsplit('/').next().unwrap_or(k)) {
                    Some("keys" | "strs" | "syms") => {
                        if let FormKind::Vector(names) = &value.unmeta().kind {
                            for name in names {
                                if let FormKind::Symbol(s) | FormKind::Keyword(s) =
                                    &name.unmeta().kind
                                {
                                    out.push(local(s));
                                }
                            }
                        }
                    }
                    Some("as") => binding_names(value, out),
                    Some(_) => {}
                    None => binding_names(key, out),
                }
            }
        }
        _ => {}
    }
}

/// The local bindings a call's head symbol is checked against. A local
/// shadows a macro: `(let [doc (fn [x] x)] (doc 1))` calls the local, it does
/// not expand `clojure.core/doc`.
#[derive(Clone, Copy)]
enum Locals<'a> {
    /// The frames of the environment evaluating the form.
    Frames,
    /// The names bound lexically around a form that is expanded ahead of its
    /// evaluation. The environment's frames say nothing about such a form:
    /// they belong to whoever asked for the expansion.
    Lexical(&'a [Arc<str>]),
}

impl Locals<'_> {
    fn binds(self, name: &str, env: &Env) -> bool {
        match self {
            Locals::Frames => env.lookup_local_frames(name).is_some(),
            Locals::Lexical(names) => names.iter().any(|n| n.as_ref() == name),
        }
    }
}

/// Binds `*ns*` to the namespace of the code being expanded, for as long as the
/// returned guard lives.
///
/// The two differ when a function body is expanded while its caller's
/// namespace is current. A macro that resolves symbols must see the namespace
/// the call is written in, as at compile time on the JVM. This holds even when
/// `*ns*` is thread-bound, by an outer expansion or by a `binding` around the
/// call of the enclosing function: the expansion is cached, so it must not
/// depend on who ran it first. `eval` under a `binding` is unaffected, since it
/// takes `env.current_ns` from `*ns*`.
pub(crate) fn bind_use_site_ns(env: &Env) -> Option<dynamics::BindingGuard> {
    let var = env.globals.lookup_var("clojure.core", "*ns*")?;
    match dynamics::deref_var(&var) {
        Some(Value::Namespace(ns)) if ns.get().name != env.current_ns => {}
        _ => return None,
    }
    let ns = env.globals.get_or_create_ns(&env.current_ns);
    Some(dynamics::push_frame(HashMap::from([(
        dynamics::var_key_of(&var),
        Value::Namespace(ns),
    )])))
}

/// If `sym` resolves to a macro in the current env, return its CljxFn.
fn resolve_macro(sym: &str, env: &Env, locals: Locals) -> Option<cljrs_value::CljxFn> {
    let parsed = Symbol::parse(sym);
    let name = parsed.name.as_ref();
    // Only unqualified symbols can be locals.
    if parsed.namespace.is_none() && locals.binds(name, env) {
        return None;
    }
    let ns: Arc<str> = env.resolve_ns_or_current(parsed.namespace.as_deref());

    let v = env.globals.lookup_in_ns(&ns, name)?;
    if let Value::Macro(f) = v {
        Some(f.get().clone())
    } else {
        None
    }
}

/// Convert a `Value` to a `Form` (inverse of `form_to_value`).
///
/// Used to convert a macro's output back to a Form for further evaluation.
pub fn value_to_form(val: &Value, span: Span) -> EvalResult<Form> {
    let kind = match val {
        Value::Nil => FormKind::Nil,
        Value::Bool(b) => FormKind::Bool(*b),
        Value::Long(n) => FormKind::Int(*n),
        Value::Double(f) => FormKind::Float(*f),
        Value::Str(s) => FormKind::Str(s.get().clone()),
        Value::Char(c) => FormKind::Char(*c),
        Value::BigInt(b) => FormKind::BigInt(b.get().to_string()),
        Value::BigDecimal(d) => FormKind::BigDecimal(d.get().to_string()),
        Value::Ratio(r) => FormKind::Ratio(format!("{}/{}", r.get().numer(), r.get().denom())),

        Value::Symbol(s) => FormKind::Symbol(s.get().full_name()),
        Value::Keyword(k) => FormKind::Keyword(k.get().full_name()),

        Value::List(l) => {
            let items = l.get();
            // Reconstruct reader special forms that were encoded as lists by form_to_value.
            let head_sym = items.iter().next().and_then(|v| {
                if let Value::Symbol(s) = v {
                    Some(s.get().name.clone())
                } else {
                    None
                }
            });
            match (head_sym.as_deref(), items.count()) {
                (Some("syntax-quote"), 2) => {
                    let inner = value_to_form(items.iter().nth(1).unwrap(), span.clone())?;
                    FormKind::SyntaxQuote(Box::new(inner))
                }
                (Some("unquote"), 2) => {
                    let inner = value_to_form(items.iter().nth(1).unwrap(), span.clone())?;
                    FormKind::Unquote(Box::new(inner))
                }
                (Some("unquote-splicing"), 2) => {
                    let inner = value_to_form(items.iter().nth(1).unwrap(), span.clone())?;
                    FormKind::UnquoteSplice(Box::new(inner))
                }
                _ => {
                    let forms: Vec<Form> = items
                        .iter()
                        .map(|v| value_to_form(v, span.clone()))
                        .collect::<EvalResult<_>>()?;
                    FormKind::List(forms)
                }
            }
        }
        Value::Vector(v) => {
            let forms: Vec<Form> = v
                .get()
                .iter()
                .map(|v| value_to_form(v, span.clone()))
                .collect::<EvalResult<_>>()?;
            FormKind::Vector(forms)
        }
        Value::Map(m) => {
            let mut forms = Vec::new();
            let mut err: Option<EvalError> = None;
            let sc = span.clone();
            m.for_each(|k, v| {
                if err.is_none() {
                    match (value_to_form(k, sc.clone()), value_to_form(v, sc.clone())) {
                        (Ok(kf), Ok(vf)) => {
                            forms.push(kf);
                            forms.push(vf);
                        }
                        (Err(e), _) | (_, Err(e)) => err = Some(e),
                    }
                }
            });
            if let Some(e) = err {
                return Err(e);
            }
            FormKind::Map(forms)
        }
        Value::Set(s) => {
            let forms: Vec<Form> = s
                .iter()
                .map(|v| value_to_form(v, span.clone()))
                .collect::<EvalResult<_>>()?;
            FormKind::Set(forms)
        }

        // Lazy sequences and cons cells: materialize into a list form.
        // This handles macro output like (cons 'do (map ...)).
        Value::LazySeq(ls) => {
            return value_to_form(
                &ls.get()
                    .try_realize()
                    .map_err(crate::env::error::realize_error_to_eval_error)?,
                span,
            );
        }
        Value::Cons(_) | Value::ChunkedCons(_) => {
            let mut items: Vec<Form> = Vec::new();
            let mut cur = val.clone();
            loop {
                match cur {
                    Value::Cons(cell) => {
                        items.push(value_to_form(&cell.get().head, span.clone())?);
                        cur = cell.get().tail.clone();
                    }
                    Value::ChunkedCons(cell) => {
                        for v in cell.get().chunk() {
                            items.push(value_to_form(v, span.clone())?);
                        }
                        cur = cell.get().rest().clone();
                    }
                    Value::LazySeq(ls) => {
                        cur = ls
                            .get()
                            .try_realize()
                            .map_err(crate::env::error::realize_error_to_eval_error)?
                    }
                    Value::List(l) => {
                        for v in l.get().iter() {
                            items.push(value_to_form(v, span.clone())?);
                        }
                        break;
                    }
                    Value::Nil => break,
                    _ => break,
                }
            }
            FormKind::List(items)
        }

        Value::Uuid(u) => {
            let uuid_str = uuid::Uuid::from_u128(u.get().0).to_string();
            FormKind::TaggedLiteral(
                "uuid".to_string(),
                Box::new(Form::new(FormKind::Str(uuid_str), span.clone())),
            )
        }

        // WithMeta: keep the annotation as a `^meta` wrapper so metadata a
        // macro received (or attached) survives back into the AST.
        //
        // The annotation is *quoted*: it is already a value, and re-analysing
        // it would resolve its contents as code — `{:tag 'String}` would look
        // up `String`, and `{:arglists '([x])}` would look up `x`.
        Value::WithMeta(inner, meta) => {
            if matches!(**meta, Value::Nil) {
                return value_to_form(inner, span);
            }
            let inner_form = value_to_form(inner, span.clone())?;
            let meta_form = value_to_form(meta, span.clone())?;
            let quoted_meta = Form::new(FormKind::Quote(Box::new(meta_form)), span.clone());
            FormKind::Meta(Box::new(quoted_meta), Box::new(inner_form))
        }

        Value::Pattern(p) => FormKind::Regex(p.get().as_str().to_string()),

        // Non-data types: wrap in a symbol placeholder (best effort).
        other => FormKind::Symbol(format!("#<{}>", other.type_name())),
    };
    Ok(Form::new(kind, span))
}

#[cfg(test)]
mod reader_cond_macro_tests {
    use super::*;
    use crate::interp::eval::eval;
    use cljrs_reader::Parser;

    #[test]
    fn splicing_reader_conditional_supplies_macro_arguments() {
        let runtime = crate::Runtime::builder().build().unwrap();
        let mut env = runtime.env("user");
        let source = "(defmacro args [& xs] (cons 'vector xs)) (args #?@(:rust [1 2]))";
        let mut parser = Parser::new(source.into(), "<test>".into());
        let mut result = Value::Nil;
        for form in parser.parse_all().unwrap() {
            result = eval(&form, &mut env).unwrap();
        }
        assert_eq!(format!("{result}"), "[1 2]");
    }

    #[test]
    fn unmatched_splice_supplies_no_macro_arguments() {
        let runtime = crate::Runtime::builder().build().unwrap();
        let mut env = runtime.env("user");
        let source = "(defmacro args [& xs] (cons 'vector xs)) (args #?@(:clj [1 2]))";
        let mut parser = Parser::new(source.into(), "<test>".into());
        let mut result = Value::Nil;
        for form in parser.parse_all().unwrap() {
            result = eval(&form, &mut env).unwrap();
        }
        assert_eq!(format!("{result}"), "[]");
    }
}
