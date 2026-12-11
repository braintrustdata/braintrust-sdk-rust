use async_trait::async_trait;
use futures::future::BoxFuture;
use std::marker::PhantomData;

use anyhow::Result;

use super::types::TaskHooks;

/// Task trait for transforming inputs to outputs
///
/// Tasks can be async functions, closures, or custom structs implementing this trait.
/// Callback errors use `anyhow::Result` to preserve application error causes.
///
/// `E` is the case's expected value type, available through
/// [`TaskHooks::expected`]. It defaults to the output type. A task that does
/// not read the expected value can implement `Task<I, O, E>` for every `E`.
#[async_trait]
pub trait Task<I, O, E = O>: Send + Sync {
    /// Whether evaluation runs should invoke this callback on their blocking pool.
    /// Override together with `run_blocking` for synchronous work; async tasks use the defaults.
    fn is_blocking(&self) -> bool {
        false
    }

    /// Synchronous callback body used when `is_blocking()` returns true.
    /// The evaluation runner calls this on an isolated blocking pool.
    fn run_blocking(&self, _input: &I, _hooks: &TaskHooks<'_, I, O, E>) -> Result<O> {
        anyhow::bail!("task has no synchronous callback")
    }

    /// Execute the task on the given input
    async fn run(&self, input: &I, hooks: &TaskHooks<'_, I, O, E>) -> Result<O>;
}

/// Wrapper for sync task functions
///
/// This allows sync functions to be used as tasks in both async and sync evaluators.
/// Evaluation runs isolate this callback from the delivery runtime's blocking pool.
/// Direct calls to `Task::run` execute the callback on the calling thread.
pub struct SyncFnTask<I, O, F, E = O>
where
    F: Fn(&I, &TaskHooks<'_, I, O, E>) -> Result<O> + Send + Sync,
{
    func: F,
    _phantom: PhantomData<(I, O, E)>,
}

impl<I, O, F, E> SyncFnTask<I, O, F, E>
where
    F: Fn(&I, &TaskHooks<'_, I, O, E>) -> Result<O> + Send + Sync,
{
    pub fn new(func: F) -> Self {
        Self {
            func,
            _phantom: PhantomData,
        }
    }
}

#[async_trait]
impl<I, O, E, F> Task<I, O, E> for SyncFnTask<I, O, F, E>
where
    F: Fn(&I, &TaskHooks<'_, I, O, E>) -> Result<O> + Send + Sync,
    I: Send + Sync,
    O: Send + Sync,
    E: Send + Sync,
{
    fn is_blocking(&self) -> bool {
        true
    }

    async fn run(&self, input: &I, hooks: &TaskHooks<'_, I, O, E>) -> Result<O> {
        self.run_blocking(input, hooks)
    }

    fn run_blocking(&self, input: &I, hooks: &TaskHooks<'_, I, O, E>) -> Result<O> {
        (self.func)(input, hooks)
    }
}

/// Supply type context for a reusable async task closure without wrapping it.
/// The returned callable directly implements [`Task`]. Its future may borrow
/// this invocation's input and hooks across await points.
pub fn task<I, O, E, F>(callback: F) -> F
where
    F: for<'a> Fn(&'a I, &'a TaskHooks<'a, I, O, E>) -> BoxFuture<'a, Result<O>> + Send + Sync,
{
    callback
}

#[async_trait]
impl<I, O, E, F> Task<I, O, E> for F
where
    F: for<'a> Fn(&'a I, &'a TaskHooks<'a, I, O, E>) -> BoxFuture<'a, Result<O>> + Send + Sync,
    I: Send + Sync,
    O: Send + Sync,
    E: Send + Sync,
{
    async fn run(&self, input: &I, hooks: &TaskHooks<'_, I, O, E>) -> Result<O> {
        self(input, hooks).await
    }
}

/// Synchronous task without hooks, dispatched on the run's managed blocking pool.
/// It does not read the expected value, so it runs with any expected type.
pub struct SimpleFnTask<I, O, F>
where
    F: Fn(&I) -> Result<O> + Send + Sync,
{
    func: F,
    _phantom: PhantomData<(I, O)>,
}

impl<I, O, F> SimpleFnTask<I, O, F>
where
    F: Fn(&I) -> Result<O> + Send + Sync,
{
    pub fn new(func: F) -> Self {
        Self {
            func,
            _phantom: PhantomData,
        }
    }
}

#[async_trait]
impl<I, O, E, F> Task<I, O, E> for SimpleFnTask<I, O, F>
where
    F: Fn(&I) -> Result<O> + Send + Sync,
    I: Send + Sync,
    O: Send + Sync,
    E: Send + Sync,
{
    fn is_blocking(&self) -> bool {
        true
    }

    async fn run(&self, input: &I, _hooks: &TaskHooks<'_, I, O, E>) -> Result<O> {
        self.run_blocking(input, _hooks)
    }

    fn run_blocking(&self, input: &I, _hooks: &TaskHooks<'_, I, O, E>) -> Result<O> {
        (self.func)(input)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_simple_fn_task() {
        let task = SimpleFnTask::new(|input: &String| Ok(input.to_uppercase()));

        let task: Box<dyn Task<String, String>> = Box::new(task);
        let input = String::from("hello");
        let hooks = TaskHooks::local(None);
        assert_eq!(task.run(&input, &hooks).await.unwrap(), "HELLO");
    }
}
