use anyhow::Result;
use tracing::info;

use crate::config::AppConfig;
use crate::pools::Pools;
use crate::postgis::PostgisReader;

/// Validate the configuration against the actual database (each source's
/// own, for sources with a `database`).
pub async fn validate_config(config: &AppConfig, pools: &Pools) -> Result<bool> {
    info!("Connecting to database for validation...");
    let default = if config.sources.iter().any(|s| s.database.is_none()) {
        Some(PostgisReader::connect(&config.database).await?)
    } else {
        None
    };

    let mut all_valid = true;
    let mut warned = false;

    for source in &config.sources {
        println!("Source: {}", source.name);
        let pool = crate::source_pool(config, pools, source)?;
        let reader = match (&pool, &default) {
            (Some(pool), _) => &pool.reader,
            (None, Some(default)) => default,
            (None, None) => unreachable!("connected for every source without a database"),
        };
        if let Some(pool) = &pool {
            println!("  Database: {}", pool.key.label());
        }
        println!("  MBTiles path: {}", source.mbtiles_path);
        println!("  Zoom range: {} - {}", source.min_zoom, source.max_zoom);

        // Check MBTiles path is writable
        if let Some(parent) = std::path::Path::new(&source.mbtiles_path).parent() {
            if !parent.exists() {
                println!(
                    "  WARNING: MBTiles parent directory does not exist: {}",
                    parent.display()
                );
                all_valid = false;
            }
        }

        for layer in &source.layers {
            println!(
                "  Layer: {} (table: {}.{})",
                layer.name,
                layer.schema.as_deref().unwrap_or("public"),
                layer.table
            );

            match reader.validate_layer(layer).await {
                Ok(checks) => {
                    // Warnings don't fail validation.
                    for warning in &checks.warnings {
                        warned = true;
                        println!("    WARNING: {}", warning);
                    }
                    if checks.issues.is_empty() {
                        println!("    OK");
                    } else {
                        all_valid = false;
                        for issue in &checks.issues {
                            println!("    ISSUE: {}", issue);
                        }
                    }
                }
                Err(e) => {
                    all_valid = false;
                    println!("    ERROR: Failed to validate: {}", e);
                }
            }

            if let Some(ref filter) = layer.filter {
                println!("    Filter: {}", filter);
            }
        }
        println!();
    }

    if all_valid && warned {
        println!("All validations passed, with warnings above.");
    } else if all_valid {
        println!("All validations passed.");
    } else {
        println!("Some validations failed. See issues above.");
    }

    Ok(all_valid)
}
