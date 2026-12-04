use crate::schema::JsonSchema;
use crate::tool::{Tool, ToolContext, ToolError, ToolOutput};
use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::future::Future;
use std::marker::PhantomData;
use troupekit_core::tool::ToolSpec;

/// A tool whose arguments are the serde struct `A` and whose body is the
/// async closure `F`. Build it with `typed_tool`; the argument schema comes
/// from `A`'s `JsonSchema` derive, so it never drifts from the type.
pub struct TypedTool<A, F> {
    spec: ToolSpec,
    f: F,
    args: PhantomData<fn() -> A>,
    held_room: bool,
}

impl<A, F> TypedTool<A, F> {
    /// Marks this tool as one that runs a member agent, or anything else
    /// that admits its own spend against the caller's period room, so its
    /// call holds no room share of its own and the member is not paused
    /// on room the call itself took. Output: the tool.
    pub fn without_held_room(mut self) -> TypedTool<A, F> {
        self.held_room = false;
        self
    }
}

/// Builds a tool called `name` from the argument type `A` and closure `f`.
///
/// `f` receives the parsed arguments and an owned [`ToolContext`], so it
/// may hold the context across awaits. Wrap the tool in an `Arc` to
/// register it. A call whose arguments do not parse as `A` returns
/// [`ToolError::InvalidArgs`] without running `f`.
///
/// # Examples
///
/// ```
/// use serde::Deserialize;
/// use std::sync::Arc;
/// use troupekit_tools::{JsonSchema, ToolContext, ToolOutput, ToolRegistry, typed_tool};
///
/// #[derive(Deserialize, JsonSchema)]
/// #[schema(crate = "::troupekit_tools")]
/// struct Args {
///     city: String,
/// }
///
/// # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
/// let weather = typed_tool("weather", "Forecast for a city", |a: Args, _ctx: ToolContext| async move {
///     Ok(ToolOutput::text(format!("Sunny in {}", a.city)))
/// });
/// let mut tools = ToolRegistry::new();
/// tools.register(Arc::new(weather))?;
/// let out = tools
///     .call("weather", serde_json::json!({ "city": "Oslo" }), &ToolContext::default())
///     .await?;
/// assert_eq!(out.content, "Sunny in Oslo");
/// # Ok(())
/// # }
/// ```
pub fn typed_tool<A, F, Fut>(name: &str, description: &str, f: F) -> TypedTool<A, F>
where
    A: DeserializeOwned + JsonSchema + Send + 'static,
    F: Fn(A, ToolContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<ToolOutput, ToolError>> + Send + 'static,
{
    let schema = A::json_schema();
    assert!(
        schema.is_object(),
        "tool arguments are a struct, so an object schema"
    );
    TypedTool {
        spec: ToolSpec {
            name: name.into(),
            description: description.into(),
            schema,
            hosted: None,
        },
        f,
        args: PhantomData,
        held_room: true,
    }
}

#[async_trait]
impl<A, F, Fut> Tool for TypedTool<A, F>
where
    A: DeserializeOwned + JsonSchema + Send + 'static,
    F: Fn(A, ToolContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<ToolOutput, ToolError>> + Send + 'static,
{
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn call(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let parsed: A =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
        (self.f)(parsed, ctx.clone()).await
    }

    fn needs_held_room(&self) -> bool {
        self.held_room
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::ToolRegistry;
    use crate::tool::{Tool, ToolContext, ToolError, ToolOutput};
    use serde::Deserialize;
    use serde_json::json;
    use std::sync::Arc;
    use troupekit_core::ids::RunId;

    #[derive(Deserialize, crate::JsonSchema)]
    #[schema(crate = "crate")]
    struct Args {
        city: String,
        days: Option<u8>,
    }

    fn weather() -> Arc<dyn Tool> {
        Arc::new(typed_tool(
            "weather",
            "Forecast for a city",
            |a: Args, _ctx: ToolContext| async move {
                Ok(ToolOutput::text(format!(
                    "{}:{}",
                    a.city,
                    a.days.map_or("none".into(), |d| d.to_string())
                )))
            },
        ))
    }

    #[test]
    fn schema_comes_from_the_struct() {
        let tool = weather();
        let s = &tool.spec().schema;
        assert_eq!(tool.spec().name, "weather");
        assert_eq!(s["type"], "object");
        assert_eq!(s["properties"]["city"]["type"], "string");
        assert_eq!(s["required"], json!(["city"]));
        assert!(s.get("$schema").is_none() && s.get("title").is_none());
    }

    #[tokio::test]
    async fn typed_tool_runs_through_registry() {
        let mut r = ToolRegistry::new();
        r.register(weather()).unwrap();
        let ctx = ToolContext::default();
        assert_eq!(
            r.call("weather", json!({"city":"Oslo"}), &ctx)
                .await
                .unwrap()
                .content,
            "Oslo:none"
        );
        assert_eq!(
            r.call("weather", json!({"city":"Oslo","days":3}), &ctx)
                .await
                .unwrap()
                .content,
            "Oslo:3"
        );
        assert!(matches!(
            r.call("weather", json!({"city":3}), &ctx).await,
            Err(ToolError::InvalidArgs(_))
        ));
    }

    #[tokio::test]
    async fn direct_call_with_bad_args_is_invalid_args() {
        let err = weather()
            .call(json!({"days":1}), &ToolContext::default())
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)), "{err}");
    }

    #[tokio::test]
    async fn closure_uses_context_across_await() {
        let tool = typed_tool("who", "Run id", |_a: Args, ctx: ToolContext| async move {
            tokio::task::yield_now().await;
            Ok(ToolOutput::text(format!("{:?}", ctx.run_id.is_some())))
        });
        let ctx = ToolContext::for_call(RunId::new(), 0, 0);
        assert_eq!(
            tool.call(json!({"city":"x"}), &ctx).await.unwrap().content,
            "true"
        );
    }
}
