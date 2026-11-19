use std::collections::{HashMap, HashSet};
use std::time::Duration;

use rusqlite::params;

use crate::config::Config;
use crate::db::main::MainDb;
use crate::ebird::region_list;
use crate::error::AppError;
use crate::js::sql_to_string;

use super::{generate_region_parents, notify};

const DELAY_BETWEEN_COUNTRIES: Duration = Duration::from_secs(5);
const MAX_STALE_FRACTION: f64 = 0.05;

struct SyncSummary {
    synced: usize,
    added: i64,
    deleted: usize,
}

struct StaleRegion {
    id: String,
    name: String,
    packs: i64,
}

async fn save_regions(db: &MainDb, regions: Vec<(String, String)>) -> Result<usize, String> {
    if regions.is_empty() {
        return Ok(0);
    }
    let count = regions.len();
    db.run(move |conn| {
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                r#"insert into "regions" ("id", "name", "long_name", "parents", "level", "has_children")
                   values (?, ?, NULL, '[]', ?, 0)
                   on conflict ("id") do update set "name" = ?, "level" = ?"#,
            )?;
            for (code, name) in &regions {
                let level = code.split('-').count() as i64;
                stmt.execute(params![code, name, level, name, level])?;
            }
        }
        tx.commit()?;
        Ok(())
    })
    .await
    .map_err(describe)?;
    tracing::info!("Synced {count} regions");
    Ok(count)
}

async fn delete_stale_regions(db: &MainDb, seen: HashSet<String>) -> Result<usize, String> {
    let (total, stale) = db
        .run(move |conn| {
            let mut packs_by_region: HashMap<String, i64> = HashMap::new();
            {
                let mut stmt =
                    conn.prepare(r#"select "region", count(*) from "packs" group by "region""#)?;
                let mut rows = stmt.query([])?;
                while let Some(row) = rows.next()? {
                    packs_by_region.insert(sql_to_string(row.get_ref(0)?), row.get(1)?);
                }
            }

            let mut total = 0usize;
            let mut stale = Vec::new();
            let mut stmt = conn.prepare(r#"select "id", "name" from "regions" order by "id""#)?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                total += 1;
                let id = sql_to_string(row.get_ref(0)?);
                if seen.contains(&id) {
                    continue;
                }
                let packs = packs_by_region.get(&id).copied().unwrap_or(0);
                stale.push(StaleRegion {
                    id,
                    name: sql_to_string(row.get_ref(1)?),
                    packs,
                });
            }
            Ok((total, stale))
        })
        .await
        .map_err(describe)?;

    if stale.is_empty() {
        tracing::info!("No stale regions: every region in the table is still listed by eBird");
        return Ok(0);
    }

    let max_stale = (total as f64 * MAX_STALE_FRACTION) as usize;
    if stale.len() > max_stale {
        return Err(format!(
            "Refusing to delete stale regions: {} of {total} regions are missing from eBird, \
             over the {max_stale} limit. Nothing was deleted. First few: {}",
            stale.len(),
            stale
                .iter()
                .take(10)
                .map(|region| region.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    let blocked: Vec<&StaleRegion> = stale.iter().filter(|region| region.packs > 0).collect();
    if !blocked.is_empty() {
        for region in &blocked {
            tracing::error!(
                "Stale region {} ({}) still has {} pack(s); deleting it would cascade to them",
                region.id,
                region.name,
                region.packs
            );
        }
        return Err(format!(
            "Refusing to delete stale regions: {} of the {} stale regions still have packs ({}). \
             Nothing was deleted. Reassign or remove those packs, then re-run.",
            blocked.len(),
            stale.len(),
            blocked
                .iter()
                .map(|region| region.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    let ids: Vec<String> = stale.iter().map(|region| region.id.clone()).collect();
    db.run(move |conn| {
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(r#"delete from "regions" where "id" = ?"#)?;
            for id in &ids {
                stmt.execute([id])?;
            }
        }
        tx.commit()?;
        Ok(())
    })
    .await
    .map_err(describe)?;

    for region in &stale {
        tracing::info!("Deleted stale region {} ({})", region.id, region.name);
    }
    tracing::info!("Deleted {} stale regions", stale.len());
    Ok(stale.len())
}

async fn region_count(db: &MainDb) -> Result<i64, String> {
    db.run(|conn| Ok(conn.query_row(r#"select count(*) from "regions""#, [], |row| row.get(0))?))
        .await
        .map_err(describe)
}

fn describe(err: AppError) -> String {
    format!("{err:?}")
}

async fn sync(config: &Config, db: &MainDb) -> Result<SyncSummary, String> {
    tracing::info!("Starting region sync...");
    let count_before = region_count(db).await?;
    let http = reqwest::Client::new();
    let api_key = config.ebird_api_key.as_deref();

    let countries = region_list(&http, api_key, "country", "world").await?;
    tracing::info!("Found {} countries", countries.len());
    if countries.is_empty() {
        return Err("eBird returned no countries; aborting before touching the table".into());
    }
    let mut seen: HashSet<String> = countries.iter().map(|(code, _)| code.clone()).collect();
    let mut total_synced = save_regions(db, countries.clone()).await?;

    for (i, (country, _)) in countries.iter().enumerate() {
        tracing::info!("Processing country: {country}");
        let (states, counties) = tokio::try_join!(
            region_list(&http, api_key, "subnational1", country),
            region_list(&http, api_key, "subnational2", country),
        )?;
        tracing::info!(
            "Found {} states and {} counties for {country}",
            states.len(),
            counties.len()
        );
        let regions: Vec<(String, String)> = states.into_iter().chain(counties).collect();
        seen.extend(regions.iter().map(|(code, _)| code.clone()));
        total_synced += save_regions(db, regions).await?;

        if i + 1 < countries.len() {
            tracing::info!(
                "Waiting {} seconds before next country...",
                DELAY_BETWEEN_COUNTRIES.as_secs()
            );
            tokio::time::sleep(DELAY_BETWEEN_COUNTRIES).await;
        }
    }

    tracing::info!("Region sync completed! Total regions synced: {total_synced}");
    let added = region_count(db).await? - count_before;
    let deleted = delete_stale_regions(db, seen).await?;

    generate_region_parents::run(db, None)
        .await
        .map_err(describe)?;

    Ok(SyncSummary {
        synced: total_synced,
        added,
        deleted,
    })
}

pub async fn run(config: &Config, db: &MainDb) -> Result<(), String> {
    let result = sync(config, db).await;
    let (title, message, priority) = match &result {
        Ok(summary) => (
            "Region sync complete",
            format!(
                "{} regions synced, {} added, {} deleted. Parents and search index rebuilt.",
                summary.synced, summary.added, summary.deleted
            ),
            None,
        ),
        Err(err) => ("Region sync FAILED", err.clone(), Some("high")),
    };
    if let Err(err) = notify(config, title, message, priority).await {
        tracing::warn!("Could not send region sync notification: {err}");
    }
    result.map(|summary| {
        tracing::info!(
            "Region sync finished: {} synced, {} added, {} deleted",
            summary.synced,
            summary.added,
            summary.deleted
        );
    })
}
