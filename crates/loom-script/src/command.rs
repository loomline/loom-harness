//! `CommandHandler` adapter for Lua-registered commands.

use async_trait::async_trait;
use loom_core::LoomError;
use loom_ext::{CommandContext, CommandHandler};

use crate::actor::ActorHandle;
use crate::convert::LuaReply;

pub(crate) struct LuaCommand {
    pub(crate) actor: ActorHandle,
    pub(crate) name: String,
    pub(crate) callback_key: String,
}

impl LuaCommand {
    fn fail(&self, message: impl Into<String>) -> LoomError {
        let message = message.into();
        self.actor
            .record_error(format!("command:{}", self.name), message.clone());
        LoomError::tool(format!(
            "extension command `{}` failed: {message}",
            self.name
        ))
    }
}

fn command_output(reply: LuaReply) -> Result<String, String> {
    match reply {
        LuaReply::String(text) => Ok(text),
        LuaReply::Nil => Ok(String::new()),
        LuaReply::Bool(value) => Ok(value.to_string()),
        LuaReply::Number(number) => Ok(number.to_string()),
        LuaReply::Table(json) => serde_json::to_string(&json).map_err(|error| error.to_string()),
    }
}

#[async_trait]
impl CommandHandler for LuaCommand {
    async fn execute(&self, args: &str, ctx: &CommandContext) -> Result<String, LoomError> {
        let result = self
            .actor
            .call_command(self.callback_key.clone(), args.to_string(), ctx.clone())
            .await;
        ctx.flush_runtime_inputs();
        let reply = result.map_err(|message| self.fail(message))?;
        command_output(reply).map_err(|message| self.fail(message))
    }
}
