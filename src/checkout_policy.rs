//! Local options for handling a Hub checkout conflict. They never leave the client.
use std::path::Path;

use agentscm::{Error, Result};
use clap::Args;
use serde_json::{Map, Value, json};

#[derive(Args, Debug, Default)]
pub struct CheckoutPolicy {
    /// Stay in this checkout when the user requires it, local changes are needed, or the client cannot target another directory.
    #[arg(long)]
    stay_in_checkout: bool,
    /// Local Git revision to use as the base for an independent worktree.
    #[arg(long)]
    worktree_base: Option<String>,
}

impl CheckoutPolicy {
    pub(crate) fn supports(tool: &str) -> bool {
        matches!(
            tool,
            "agentscm_start"
                | "agentscm_work_checkpoint"
                | "agentscm_work_overlap_start"
                | "agentscm_work_overlap_checkpoint"
        )
    }

    pub(crate) fn schema(properties: &mut Map<String, Value>) {
        properties.insert("stay_in_checkout".into(), json!({"type":"boolean","description":"Set true if the user requires this checkout, the work needs its uncommitted files, or your client cannot target another directory."}));
        properties.insert("worktree_base".into(), json!({"type":"string","description":"Local Git revision required as the base if a new worktree is needed."}));
    }

    pub(crate) fn take(arguments: &mut Value) -> std::result::Result<Self, String> {
        let Some(args) = arguments.as_object_mut() else {
            return Ok(Self::default());
        };
        let stay_in_checkout = match args.remove("stay_in_checkout") {
            None => false,
            Some(Value::Bool(value)) => value,
            _ => return Err("stay_in_checkout must be a boolean".into()),
        };
        let worktree_base = match args.remove("worktree_base") {
            None => None,
            Some(Value::String(value)) if !value.is_empty() => Some(value),
            _ => return Err("worktree_base must be a nonempty revision".into()),
        };
        Ok(Self {
            stay_in_checkout,
            worktree_base,
        })
    }

    pub(crate) fn guidance(&self, checkout: &Path, arguments: &Value) -> String {
        let args = arguments
            .get("start")
            .or_else(|| arguments.get("checkpoint"))
            .unwrap_or(arguments);
        let Some(session) = args["session"].as_str().or(arguments["session"].as_str()) else {
            return "Retry with your session ID so the same worktree can be recovered.".into();
        };
        let subject = ["work_id", "source", "request_key", "title", "task"]
            .iter()
            .find_map(|key| args.get(*key).filter(|v| !v.is_null()));
        let key = json!([session, subject]).to_string();
        crate::writer_worktree::guidance(
            checkout,
            &key,
            args["branch"].as_str(),
            self.worktree_base.as_deref(),
            self.stay_in_checkout,
        )
    }

    pub(crate) async fn request(
        &self,
        hub: &crate::intent_cli::Hub,
        path: &str,
        request: Value,
    ) -> Result<Value> {
        let response = hub
            .call(reqwest::Method::POST, path, Some(request.clone()))
            .await;
        if let Err(Error::Hub(mut envelope)) = response {
            if envelope.code == "work_checkout_occupied" {
                let checkout = std::env::current_dir()?;
                let root = crate::intent_cli::repo_root(&checkout).unwrap_or(checkout);
                let guidance = self.guidance(&root, &request);
                envelope.message.push(' ');
                envelope.message.push_str(&guidance);
            }
            return Err(Error::Hub(envelope));
        }
        response
    }
}
