use crate::outcome::execution;
use crate::ToolDispatchError;

pub(crate) async fn block_on<T, F>(tool: &str, work: F) -> Result<T, ToolDispatchError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, ToolDispatchError> + Send + 'static,
{
    let tool = tool.to_string();
    match tokio::task::spawn_blocking(move || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
    })
    .await
    {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Err(execution(&tool, "tool panicked")),
        Err(error) => Err(execution(&tool, format!("tool task failed: {error}"))),
    }
}
