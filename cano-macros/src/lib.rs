//! # cano-macros
//!
//! Procedural macros backing the [`cano`](https://docs.rs/cano) workflow engine.
//!
//! The crate exposes one attribute macro per `cano` core trait, all of which
//! perform the same async-fn-to-`Pin<Box<dyn Future + Send>>` rewrite that the
//! `async-trait` crate does. Splitting the macro by trait name (rather than a
//! single generic `async_trait`) gives a more self-documenting attribute at the
//! developer side: `#[cano::task]` on `impl Task` is immediately scannable for
//! what the impl is.
//!
//! These macros are intended to be used via their namespaced paths in `cano`:
//!
//! - `#[cano::task]` — for `impl Task` (and the `Task` trait definition itself) (`since 0.10.0` · **wasm-supported**)
//! - `#[cano::task::router]` — for `impl RouterTask` and the `RouterTask` trait (`since 0.12.0` · **wasm-supported**)
//! - `#[cano::task::poll]` — for `impl PollTask` and the `PollTask` trait (`since 0.12.0` · **wasm-supported**)
//! - `#[cano::task::timer]` — for `impl TimerTask` and the `TimerTask` trait (`since 0.15.0` · **wasm-supported**)
//! - `#[cano::task::batch]` — for `impl BatchTask` and the `BatchTask` trait (`since 0.12.0` · **wasm-supported**)
//! - `#[cano::task::stepped]` — for `impl SteppedTask` and the `SteppedTask` trait (`since 0.12.0` · **wasm-supported**)
//! - `#[cano::task::suspend]` — for `impl SuspendTask` and the `SuspendTask` trait (`since 0.17.0` · **wasm-supported**)
//! - `#[cano::task::stream]` — for `impl StreamTask` and the `StreamTask` trait (`since 0.15.0` · **wasm-supported**)
//! - `#[cano::saga::task]` — for `impl CompensatableTask` (`since 0.12.0` · **wasm-supported**)
//! - `#[cano::resource]` — for `impl Resource` and the `Resource` trait (`since 0.10.0` · **wasm-supported**)
//! - `#[cano::checkpoint_store]` — for `impl CheckpointStore` and the `CheckpointStore` trait (`since 0.12.0` · **wasm-supported**)
//! - `#[cano::scheduler_store]` — for `impl SchedulerStore` and the `SchedulerStore` trait (`since 0.17.0` · **not wasm-supported** (native only))
//!
//! All are functionally identical in the async-rewrite they perform; they differ
//! only in name. New traits that need async-fn-in-dyn rewriting can ship their
//! own `cano-macros` attribute alongside.

use proc_macro::TokenStream;

mod async_rewrite;
mod attr_args;
mod batch_task_impl;
mod checkpoint_store_impl;
mod compensatable_task_impl;
mod from_resources;
mod model;
mod poll_task_impl;
mod resource_derive;
mod router_task_impl;
mod stepped_task_impl;
mod stream_task_impl;
mod suspend_task_impl;
mod task_impl;
mod timer_task_impl;

/// Derive a `from_resources(&Resources) -> CanoResult<Self>` constructor that
/// pulls each field out of a `cano::Resources` map.
///
/// **Availability:** since `0.10.0` · **wasm-supported**
///
/// Each field must be `Arc<T>`. A plain field is looked up by its type
/// (`Resources::get_arc::<T>()`); `#[res("name")]` looks it up by name
/// (`Resources::get_named_arc::<T>("name")`).
///
/// # Example
///
/// ```ignore
/// use cano::prelude::*;
/// use std::sync::Arc;
///
/// #[derive(FromResources)]
/// struct Deps {
///     board: Arc<Blackboard>,
///     #[res("audit")]
///     audit: Arc<Blackboard>,
/// }
/// ```
#[proc_macro_derive(FromResources, attributes(res))]
pub fn derive_from_resources(input: TokenStream) -> TokenStream {
    from_resources::expand(input.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Apply to `impl Task for ...` blocks (or the `Task` trait definition itself).
///
/// **Availability:** since `0.10.0` · **wasm-supported**
///
/// Rewrites every `async fn` method into a method returning
/// `Pin<Box<dyn Future<Output = ...> + Send + 'async_trait>>`, the same shape
/// `async-trait` produces. This makes the methods callable through
/// `dyn Task<...>`.
///
/// Use as `#[cano::task]`.
///
/// Two surface forms are supported:
///
/// 1. **Trait-impl form:** `#[task] impl Task<S> for X { ... }` — user
///    writes the trait header.
/// 2. **Inherent-impl form:** `#[task(state = S)] impl X { ... }` —
///    user writes only the inherent block; the macro builds the trait header
///    and requires `run`.
///
/// In both forms `run` may omit the resources parameter (`async fn run(&self)`);
/// the macro inserts `_res: &Resources`. On any other trait impl the macro only
/// performs the async rewrite.
///
/// For compensatable (saga) tasks, use [`#[cano::saga::task]`](compensatable_task)
/// instead.
///
/// # Example
///
/// ```ignore
/// use cano::task;
///
/// #[task(state = MyState)]
/// impl MyTask {
///     async fn run(&self) -> Result<MyState, CanoError> {
///         Ok(MyState::Done)
///     }
/// }
/// ```
#[proc_macro_attribute]
pub fn task(attr: TokenStream, item: TokenStream) -> TokenStream {
    task_impl::expand(attr.into(), item.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Apply to `impl cano::Resource for ...` blocks (or the `Resource` trait definition itself).
///
/// **Availability:** since `0.10.0` · **wasm-supported**
///
/// Rewrites every `async fn` method into a method returning
/// `Pin<Box<dyn Future<Output = ...> + Send + 'async_trait>>` and emits
/// `__cano_has_setup` / `__cano_has_teardown` hints when `setup` / `teardown` are
/// absent so stateless resources skip no-op lifecycle calls. Do not apply to an
/// unrelated local trait also named `Resource`.
#[proc_macro_attribute]
pub fn resource(attr: TokenStream, item: TokenStream) -> TokenStream {
    if !attr.is_empty() {
        return async_rewrite::rewrite(attr, item, "resource");
    }
    if let Ok(mut impl_block) = syn::parse::<syn::ItemImpl>(item.clone()) {
        let is_resource_impl = impl_block
            .trait_
            .as_ref()
            .and_then(|(path, _)| path.segments.last())
            .is_some_and(|seg| seg.ident == "Resource");
        let has_macro_item = impl_block
            .items
            .iter()
            .any(|it| matches!(it, syn::ImplItem::Macro(_)));
        if is_resource_impl && !has_macro_item {
            let has_fn = |name: &str| {
                impl_block
                    .items
                    .iter()
                    .any(|it| matches!(it, syn::ImplItem::Fn(f) if f.sig.ident == name))
            };
            let add_setup = !has_fn("setup") && !has_fn("__cano_has_setup");
            let add_teardown = !has_fn("teardown") && !has_fn("__cano_has_teardown");
            if add_setup {
                impl_block.items.push(syn::parse_quote! {
                    fn __cano_has_setup(&self) -> bool {
                        false
                    }
                });
            }
            if add_teardown {
                impl_block.items.push(syn::parse_quote! {
                    fn __cano_has_teardown(&self) -> bool {
                        false
                    }
                });
            }
        }
        return async_rewrite::rewrite_impl(impl_block)
            .unwrap_or_else(syn::Error::into_compile_error)
            .into();
    }
    async_rewrite::rewrite(attr, item, "resource")
}

/// Apply to the `SchedulerStore` trait definition, an
/// `impl SchedulerStore for T` block, or an inherent `impl T { ... }` block.
///
/// **Availability:** since `0.17.0` · **not wasm-supported** (native only)
///
/// Two surface forms on impl blocks:
///
/// 1. **Trait-impl form:** `#[scheduler_store] impl SchedulerStore for T { ... }`.
/// 2. **Inherent-impl form:** `#[scheduler_store] impl T { async fn load(..); async fn
///    compare_and_swap(..); async fn remove(..); }` — the macro builds the
///    `impl SchedulerStore for T` header and enforces that all three methods are present.
#[proc_macro_attribute]
pub fn scheduler_store(attr: TokenStream, item: TokenStream) -> TokenStream {
    if let Ok(item_impl) = syn::parse::<syn::ItemImpl>(item.clone())
        && item_impl.trait_.is_none()
    {
        return checkpoint_store_impl::expand(
            &checkpoint_store_impl::SCHEDULER_STORE,
            attr.into(),
            item.into(),
        )
        .unwrap_or_else(syn::Error::into_compile_error)
        .into();
    }
    async_rewrite::rewrite(attr, item, "scheduler_store")
}

/// Apply to the `CheckpointStore` trait definition, an
/// `impl CheckpointStore for T` block, or — for less boilerplate — an inherent
/// `impl T { ... }` block.
///
/// **Availability:** since `0.12.0` · **wasm-supported**
///
/// Two surface forms on impl blocks:
///
/// 1. **Trait-impl form:** `#[checkpoint_store] impl CheckpointStore for T { ... }` —
///    user writes the trait header.
/// 2. **Inherent-impl form:** `#[checkpoint_store] impl T { async fn append(..); async fn
///    load_run(..); async fn clear(..); }` — the macro builds the `impl CheckpointStore for T`
///    header and enforces that all three methods are present. (`CheckpointStore` takes no type
///    parameters, so there are no attribute args.)
///
/// Either way, every `async fn` is rewritten to return
/// `Pin<Box<dyn Future<Output = ...> + Send + 'async_trait>>`. On the trait definition the macro
/// just performs that rewrite.
#[proc_macro_attribute]
pub fn checkpoint_store(attr: TokenStream, item: TokenStream) -> TokenStream {
    if let Ok(item_impl) = syn::parse::<syn::ItemImpl>(item.clone())
        && item_impl.trait_.is_none()
    {
        return checkpoint_store_impl::expand(
            &checkpoint_store_impl::CHECKPOINT_STORE,
            attr.into(),
            item.into(),
        )
        .unwrap_or_else(syn::Error::into_compile_error)
        .into();
    }
    async_rewrite::rewrite(attr, item, "checkpoint_store")
}

/// Apply to the `CompensatableTask` trait definition, an
/// `impl CompensatableTask<S> for T` block, or — for less boilerplate — an
/// inherent `impl T { ... }` block.
///
/// **Availability:** since `0.12.0` · **wasm-supported**
///
/// Use as `#[cano::saga::task]`.
///
/// Two surface forms on impl blocks:
///
/// 1. **Trait-impl form:** `#[saga::task] impl CompensatableTask<S> for T { type Output =
///    O; async fn run(..); async fn compensate(..); }` — user writes the trait header.
/// 2. **Inherent-impl form:** `#[saga::task(state = S)] impl T { type Output =
///    O; async fn run(..); async fn compensate(..); }` — the macro builds the
///    `impl CompensatableTask<S> for T` header from the attribute args and enforces that
///    `type Output`, `run`, and `compensate` are present (`config` / `name` may be overridden).
///
/// `run` / `compensate` may omit the resources parameter; the macro inserts
/// `_res: &Resources`. Either way, every `async fn` is rewritten to return
/// `Pin<Box<dyn Future<Output = ...> + Send + 'async_trait>>`. On the trait definition the macro
/// just performs that rewrite.
#[proc_macro_attribute]
pub fn compensatable_task(attr: TokenStream, item: TokenStream) -> TokenStream {
    compensatable_task_impl::expand(attr.into(), item.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Apply to the `RouterTask` trait definition, an
/// `impl RouterTask<S> for T` block, or — for less boilerplate — an
/// inherent `impl T { ... }` block.
///
/// **Availability:** since `0.12.0` · **wasm-supported**
///
/// Use as `#[cano::task::router]`.
///
/// Two surface forms on impl blocks:
///
/// 1. **Trait-impl form:** `#[task::router] impl RouterTask<S> for T { async fn route(..) { ... } }` —
///    user writes the trait header. The macro async-rewrites the `RouterTask` impl AND emits a
///    companion `impl Task<S> for T` that delegates `Task::run` → `RouterTask::route`.
/// 2. **Inherent-impl form:** `#[task::router(state = S)] impl T { async fn route(..) { ... } }` —
///    the macro builds the `impl RouterTask<S> for T` header from the attribute args, enforces
///    that `route` is present (`config` / `name` may be overridden), and emits the same companion
///    `impl Task<S> for T`.
///
/// On a trait definition (`#[task::router] pub trait RouterTask ...`) the macro just performs the
/// async-fn-in-trait rewrite.
///
/// Because a blanket `impl<R: RouterTask<..>> Task<..> for R` would conflict (E0119) with the
/// analogous blanket impls for the other specialized task traits — a type can implement more than
/// one — the companion `Task` impl is generated per-use-site rather than as a blanket.
#[proc_macro_attribute]
pub fn router_task(attr: TokenStream, item: TokenStream) -> TokenStream {
    router_task_impl::expand(attr.into(), item.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Apply to the `BatchTask` trait definition, an
/// `impl BatchTask<S> for T` block, or — for less boilerplate — an
/// inherent `impl T { ... }` block.
///
/// **Availability:** since `0.12.0` · **wasm-supported**
///
/// Use as `#[cano::task::batch]`.
///
/// Two surface forms are supported on impl blocks:
///
/// 1. **Trait-impl form:** `#[task::batch] impl BatchTask<S> for T { type Item = I; type ItemOutput = O; ... }` —
///    user writes the trait header. The macro async-rewrites the `BatchTask` impl AND emits a
///    companion `impl Task<S> for T` that delegates `Task::run` → `run_batch`.
/// 2. **Inherent-impl form:** `#[task::batch(state = S)] impl T { async fn load(..); async fn process_item(..); async fn finish(..); }` —
///    the macro builds the `impl BatchTask<S> for T` header from the attribute args,
///    infers `type Item` from the `&T` parameter of `process_item` and `type ItemOutput` from
///    its return type, enforces that `load`, `process_item`, and `finish` are present
///    (`concurrency`, `item_retry`, `config`, `name` may be overridden), and emits the same
///    companion `impl Task<S> for T`.
///
/// On a trait definition (`#[task::batch] pub trait BatchTask ...`) the macro just performs the
/// async-fn-in-trait rewrite.
///
/// Because a blanket `impl<B: BatchTask<..>> Task<..> for B` would conflict (E0119) with the
/// analogous blanket impls for the other specialized task traits — a type can implement more than
/// one — the companion `Task` impl is generated per-use-site rather than as a blanket.
///
/// `Task::run` always delegates to the `::cano::task::batch::run_batch` free function (it is
/// never inlined into the generated code) because the fan-out loop requires `futures_util`,
/// which is not a direct dependency of external callers.
#[proc_macro_attribute]
pub fn batch_task(attr: TokenStream, item: TokenStream) -> TokenStream {
    batch_task_impl::expand(attr.into(), item.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Apply to the `PollTask` trait definition, an
/// `impl PollTask<S> for T` block, or — for less boilerplate — an
/// inherent `impl T { ... }` block.
///
/// **Availability:** since `0.12.0` · **wasm-supported**
///
/// Use as `#[cano::task::poll]`.
///
/// Two surface forms on impl blocks:
///
/// 1. **Trait-impl form:** `#[task::poll] impl PollTask<S> for T { async fn poll(..) { ... } }` —
///    user writes the trait header. The macro async-rewrites the `PollTask` impl AND emits a
///    companion `impl Task<S> for T` that delegates `Task::run` via the `run_poll_loop` helper.
/// 2. **Inherent-impl form:** `#[task::poll(state = S)] impl T { async fn poll(..) { ... } }` —
///    the macro builds the `impl PollTask<S> for T` header from the attribute args, enforces
///    that `poll` is present (`config` / `name` may be overridden), and emits the same companion
///    `impl Task<S> for T`.
///
/// On a trait definition (`#[task::poll] pub trait PollTask ...`) the macro just performs the
/// async-fn-in-trait rewrite.
///
/// Because a blanket `impl<P: PollTask<..>> Task<..> for P` would conflict (E0119) with the
/// analogous blanket impls for the other specialized task traits — a type can implement more than
/// one — the companion `Task` impl is generated per-use-site rather than as a blanket.
#[proc_macro_attribute]
pub fn poll_task(attr: TokenStream, item: TokenStream) -> TokenStream {
    poll_task_impl::expand(attr.into(), item.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Apply to the `TimerTask` trait definition, an
/// `impl TimerTask<S> for T` block, or — for less boilerplate — an
/// inherent `impl T { ... }` block.
///
/// **Availability:** since `0.15.0` · **wasm-supported**
///
/// Use as `#[cano::task::timer]`.
///
/// Two surface forms on impl blocks:
///
/// 1. **Trait-impl form:** `#[task::timer] impl TimerTask<S> for T { async fn wait(..) { ... } async fn after_wait(..) { ... } }` —
///    user writes the trait header. The macro async-rewrites the `TimerTask` impl AND emits a
///    companion `impl Task<S> for T` whose `Task::run` sleeps for the returned `TimerOutcome`
///    (via the `run_timer` helper) then calls `after_wait`.
/// 2. **Inherent-impl form:** `#[task::timer(state = S)] impl T { async fn wait(..) { ... } async fn after_wait(..) { ... } }` —
///    the macro builds the `impl TimerTask<S> for T` header from the attribute args, enforces
///    that both `wait` and `after_wait` are present (`config` / `name` may be overridden), and emits
///    the same companion `impl Task<S> for T`.
///
/// On a trait definition (`#[task::timer] pub trait TimerTask ...`) the macro just performs the
/// async-fn-in-trait rewrite.
///
/// Because a blanket `impl<T: TimerTask<..>> Task<..> for T` would conflict (E0119) with the
/// analogous blanket impls for the other specialized task traits — a type can implement more than
/// one — the companion `Task` impl is generated per-use-site rather than as a blanket.
///
/// Both forms route `Task::run` through `::cano::task::timer::run_timer`, so the user crate
/// needs no direct `tokio` dependency.
#[proc_macro_attribute]
pub fn timer_task(attr: TokenStream, item: TokenStream) -> TokenStream {
    timer_task_impl::expand(attr.into(), item.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Apply to the `SteppedTask` trait definition, an
/// `impl SteppedTask<S> for T` block, or — for less boilerplate — an
/// inherent `impl T { ... }` block.
///
/// **Availability:** since `0.12.0` · **wasm-supported**
///
/// Use as `#[cano::task::stepped]`.
///
/// Two surface forms on impl blocks:
///
/// 1. **Trait-impl form:** `#[task::stepped] impl SteppedTask<S> for T { type Cursor = C; async fn step(..) { ... } }` —
///    user writes the trait header. The macro async-rewrites the `SteppedTask` impl AND emits a
///    companion `impl Task<S> for T` that delegates `Task::run` via the `run_stepped` helper.
/// 2. **Inherent-impl form:** `#[task::stepped(state = S)] impl T { async fn step(..) { ... } }` —
///    the macro builds the `impl SteppedTask<S> for T` header from the attribute args, infers
///    `type Cursor` from the `Option<C>` third parameter of `step`, enforces that `step` is present
///    (`config` / `name` may be overridden), and emits the same companion `impl Task<S> for T`.
///
/// On a trait definition (`#[task::stepped] pub trait SteppedTask ...`) the macro just performs the
/// async-fn-in-trait rewrite.
///
/// Because a blanket `impl<S: SteppedTask<..>> Task<..> for S` would conflict (E0119) with the
/// analogous blanket impls for the other specialized task traits — a type can implement more than
/// one — the companion `Task` impl is generated per-use-site rather than as a blanket.
#[proc_macro_attribute]
pub fn stepped_task(attr: TokenStream, item: TokenStream) -> TokenStream {
    stepped_task_impl::expand(attr.into(), item.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Apply to the `SuspendTask` trait definition, an
/// `impl SuspendTask<S> for T` block, or an inherent `impl T { ... }` block.
///
/// **Availability:** since `0.17.0` · **wasm-supported**
///
/// Use as `#[cano::task::suspend]`.
///
/// Two surface forms on impl blocks:
///
/// 1. **Trait-impl form:** `#[task::suspend] impl SuspendTask<S> for T { type Input = I; async fn suspend(..); async fn resume(..); }`.
/// 2. **Inherent-impl form:** `#[task::suspend(state = S)] impl T { async fn suspend(..); async fn resume(..); }` —
///    the macro builds the `impl SuspendTask<S> for T` header, infers `type Input` from the
///    `input` parameter of `resume`, and requires `suspend` and `resume` (`config` / `name`
///    may be overridden).
///
/// No companion `impl Task<S> for T` is emitted: parking a run needs the engine path, so a
/// suspend task cannot be a `register_split` branch.
///
/// On a trait definition the macro just performs the async-fn-in-trait rewrite.
#[proc_macro_attribute]
pub fn suspend_task(attr: TokenStream, item: TokenStream) -> TokenStream {
    suspend_task_impl::expand(attr.into(), item.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Apply to the `StreamTask` trait definition, an `impl StreamTask<S> for T`
/// block, or an inherent `impl T { ... }` block.
///
/// **Availability:** since `0.15.0` · **wasm-supported**
///
/// Use as `#[cano::task::stream]`. `StreamTask` is a genuine stream-processing model:
/// consume an `impl Stream` continuously, flush per [`StreamWindow`] window, run until
/// the workflow's `CancellationToken` fires, and persist a resumable cursor (via
/// [`Workflow::register`]). Per-item errors are governed by [`StreamErrorPolicy`].
///
/// Two surface forms on impl blocks:
///
/// 1. **Trait-impl form:** `#[task::stream] impl StreamTask<S> for T { type Item = ..; .. }`.
/// 2. **Inherent-impl form:** `#[task::stream(state = S)] impl T { async fn open(..) .. }` —
///    the macro infers `type Item` from `process_item`'s owned `item` parameter and
///    `type Output` / `type Cursor` from the `Ok` 2-tuple of `process_item`'s return,
///    requires `open` / `process_item` / `flush_window` / `on_close`, and emits a
///    companion `impl Task<S> for T` whose `run` forwards to `StreamTask::run_in_memory`.
///
/// On a trait definition the macro just performs the async-fn-in-trait rewrite.
#[proc_macro_attribute]
pub fn stream_task(attr: TokenStream, item: TokenStream) -> TokenStream {
    stream_task_impl::expand(attr.into(), item.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Derive an empty `cano::Resource` impl (uses the trait's default no-op
/// `setup` / `teardown`).
///
/// **Availability:** since `0.10.0` · **wasm-supported**
///
/// Apply this derive to any struct that needs to implement `Resource` but has no
/// custom lifecycle logic. The trait's `setup` and `teardown` defaults (which
/// return `Ok(())`) take effect automatically.
///
/// # Example
///
/// ```ignore
/// use cano::prelude::*;
///
/// #[derive(Resource)]
/// struct MyConfig {
///     timeout_ms: u64,
/// }
/// ```
#[proc_macro_derive(Resource)]
pub fn derive_resource(input: TokenStream) -> TokenStream {
    resource_derive::expand(input.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use quote::quote;

    #[test]
    fn duplicate_state_argument_is_rejected() {
        let Err(err) = attr_args::AttrArgs::parse(quote!(state = A, state = B)) else {
            panic!("expected duplicate state error");
        };
        assert!(err.to_string().contains("duplicate `state`"), "{err}");
    }

    #[test]
    fn non_empty_args_on_store_macros_are_rejected() {
        let err = checkpoint_store_impl::expand(
            &checkpoint_store_impl::CHECKPOINT_STORE,
            quote!(bad = 1),
            quote!(
                impl Foo {}
            ),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("#[cano::checkpoint_store]"),
            "{err}"
        );

        let err = checkpoint_store_impl::expand(
            &checkpoint_store_impl::SCHEDULER_STORE,
            quote!(bad = 1),
            quote!(
                impl Foo {}
            ),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("#[cano::scheduler_store]"),
            "{err}"
        );
    }

    #[test]
    fn owned_self_receiver_is_rejected_with_clear_error() {
        let trait_def: syn::ItemTrait = syn::parse2(quote!(
            trait Bad {
                async fn take(self);
            }
        ))
        .unwrap();
        let err = async_rewrite::rewrite_trait(trait_def).unwrap_err();
        assert!(err.to_string().contains("owned `self`"), "{err}");
    }

    #[test]
    fn duplicate_methods_consts_and_assoc_types_are_rejected_in_inherent_impls() {
        let dup_task = task_impl::expand(
            quote!(state = S),
            quote!(
                impl MyTask {
                    async fn run(&self) -> Result<S, CanoError> {
                        todo!()
                    }
                    async fn run(&self) -> Result<S, CanoError> {
                        todo!()
                    }
                }
            ),
        )
        .unwrap_err();
        assert!(
            dup_task.to_string().contains("duplicate method `run`"),
            "{dup_task}"
        );

        let const_in_task = task_impl::expand(
            quote!(state = S),
            quote!(
                impl MyTask {
                    const X: usize = 1;
                    async fn run(&self) -> Result<S, CanoError> {
                        todo!()
                    }
                }
            ),
        )
        .unwrap_err();
        assert!(
            const_in_task
                .to_string()
                .contains("unsupported item in inherent"),
            "{const_in_task}"
        );

        let dup_assoc = batch_task_impl::expand(
            quote!(state = S),
            quote!(
                impl MyBatch {
                    type Item = u32;
                    type Item = u64;
                }
            ),
        )
        .unwrap_err();
        assert!(
            dup_assoc
                .to_string()
                .contains("duplicate associated type `Item`"),
            "{dup_assoc}"
        );

        let dup_store = checkpoint_store_impl::expand(
            &checkpoint_store_impl::SCHEDULER_STORE,
            quote!(),
            quote!(
                impl MySchedStore {
                    async fn load(&self, id: &str) -> Result<Option<VersionedRecord>, CanoError> {
                        todo!()
                    }
                    async fn load(&self, id: &str) -> Result<Option<VersionedRecord>, CanoError> {
                        todo!()
                    }
                    async fn compare_and_swap(
                        &self,
                        id: &str,
                        exp: Option<u64>,
                        val: Vec<u8>,
                    ) -> Result<CasOutcome, CanoError> {
                        todo!()
                    }
                    async fn remove(&self, id: &str) -> Result<(), CanoError> {
                        todo!()
                    }
                }
            ),
        )
        .unwrap_err();
        assert!(
            dup_store.to_string().contains("duplicate method `load`"),
            "{dup_store}"
        );
    }

    #[test]
    fn inherent_scheduler_store_expands_to_cano_scheduler_store_impl() {
        let tokens = checkpoint_store_impl::expand(
            &checkpoint_store_impl::SCHEDULER_STORE,
            quote!(),
            quote!(
                impl MySchedStore {
                    async fn load(&self, _id: &str) -> Result<Option<VersionedRecord>, CanoError> {
                        Ok(None)
                    }
                    async fn compare_and_swap(
                        &self,
                        _id: &str,
                        _exp: Option<u64>,
                        _val: Vec<u8>,
                    ) -> Result<CasOutcome, CanoError> {
                        Ok(CasOutcome::Conflict)
                    }
                    async fn remove(&self, _id: &str) -> Result<(), CanoError> {
                        Ok(())
                    }
                }
            ),
        )
        .unwrap();
        let rendered = tokens.to_string();
        assert!(rendered.contains("SchedulerStore"), "{rendered}");
    }
}
