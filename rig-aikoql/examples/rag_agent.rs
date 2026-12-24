use aikoql_sdk::Client;
use rig_agent::AgentBuilder;
use rig_aikoql::{AikoqlGraphLineageTool, AikoqlVectorStore};
use rig_core::providers::openai::OpenAI;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let query = std::env::args()
        .nth(1)
        .ok_or("Pass a question as the first argument")?;
    let address = std::env::var("AIKOQL_ADDR")?;
    let embedding_model = std::env::var("AIKOQL_EMBEDDING_MODEL")?;
    let completion_model = std::env::var("RIG_COMPLETION_MODEL")?;
    let client = Client::dial(&address)
        .await?
        .with_token(std::env::var("AIKOQL_TCP_TOKEN")?);
    client.initialize().await?;

    let store = AikoqlVectorStore::new(client.clone(), embedding_model);
    let agent = AgentBuilder::new(OpenAI::from_env()?.chat(&completion_model))
        .preamble("Search AIKOQL for relevant evidence and cite document IDs when available.")
        .tool(store.clone())
        .tool(AikoqlGraphLineageTool(store))
        .build();
    println!("{}", agent.prompt(query).await?);
    client.close().await?;
    Ok(())
}
