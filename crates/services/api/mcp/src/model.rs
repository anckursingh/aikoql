//! Subcommand runners extracted verbatim from cli.rs (PRR-7).
//! No behavior changes.

/// `aikoql model install [MODEL_ID]` — the ONLY code path that downloads a
/// model (PRR-3). Installs into the local store for offline runtime use.
pub(crate) fn run_model_install(models: &[&str], model_dir: Option<&str>) {
    #[cfg(feature = "embedding-candle")]
    {
        let store = crate::model_store_dir(model_dir);
        // every model is tried, so one that cannot be fetched does not hide the others; any failure is a failed install
        let mut failed = Vec::new();
        for model_id in models {
            match aikoql_semantic::provider::CandleEmbedding::install(model_id, &store) {
                Ok(dir) => println!("Installed {model_id} into {}", dir.display()),
                Err(e) => {
                    eprintln!("install of {model_id} failed: {e}");
                    failed.push(*model_id);
                }
            }
        }
        if failed.is_empty() {
            println!("The server and ingest-dir will pick them up on their next start.");
        } else {
            eprintln!("not installed: {}", failed.join(", "));
            std::process::exit(1);
        }
    }
    #[cfg(not(feature = "embedding-candle"))]
    {
        let _ = (models, model_dir);
        eprintln!("this binary was not compiled with the embedding-candle feature");
        std::process::exit(1);
    }
}
