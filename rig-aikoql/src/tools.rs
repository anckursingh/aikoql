use crate::{
    store::{invalid, valid_koid},
    AikoqlVectorStore,
};
use rig_core::{
    completion::ToolAnnotations,
    tool::{Tool, ToolContext},
    vector_store::VectorStoreError,
};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Clone)]
pub struct AikoqlGraphLineageTool(pub AikoqlVectorStore);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AikoqlGraphLineageArgs {
    pub seed: String,
    pub relation: Option<String>,
    pub limit: Option<u64>,
}

impl Tool for AikoqlGraphLineageTool {
    const NAME: &'static str = "aikoql_graph_lineage";
    type Args = AikoqlGraphLineageArgs;
    type Output = Vec<Value>;
    type Error = VectorStoreError;

    fn description(&self) -> String {
        "Read one-hop AIKOQL lineage from an exact knowledge-object ID.".into()
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","additionalProperties":false,"required":["seed"],"properties":{
            "seed":{"type":"string","pattern":"^[a-fA-F0-9]{32}$"},
            "relation":{"type":"string"}, "limit":{"type":"integer","minimum":1,"maximum":100}
        }})
    }
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: Some(true),
            ..ToolAnnotations::default()
        }
    }
    async fn call(
        &self,
        _: &mut ToolContext,
        args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        self.0
            .lineage(
                &args.seed,
                args.relation.as_deref(),
                args.limit.unwrap_or(10),
            )
            .await
    }
}

/// Register explicitly with an authorized SDK client. This permanently erases the named object.
#[derive(Clone)]
pub struct AikoqlEraseTool(pub AikoqlVectorStore);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AikoqlEraseArgs {
    pub koid: String,
}

impl Tool for AikoqlEraseTool {
    const NAME: &'static str = "aikoql_erase";
    type Args = AikoqlEraseArgs;
    type Output = Value;
    type Error = VectorStoreError;

    fn description(&self) -> String {
        "Permanently erase the AIKOQL object with this exact KOID using the server's governed erasure API.".into()
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","additionalProperties":false,"required":["koid"],"properties":{
            "koid":{"type":"string","pattern":"^[a-fA-F0-9]{32}$"}
        }})
    }
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: Some(false),
            destructive_hint: Some(true),
            ..ToolAnnotations::default()
        }
    }
    async fn call(&self, _: &mut ToolContext, args: Self::Args) -> Result<Value, Self::Error> {
        if !valid_koid(&args.koid) {
            return Err(invalid("erase requires a valid KOID"));
        }
        self.0
            .call("forget", json!({"mode":"erase","koid":args.koid}))
            .await
    }
}
