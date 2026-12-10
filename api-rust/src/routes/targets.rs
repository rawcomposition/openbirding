use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{any, get, post};
use axum::{Json, Router, middleware};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde_json::{Map, Value, json};

use crate::db::month_sums::{self, MONTHS, MonthSums};
use crate::db::targets::TargetsDb;
use crate::error::{AppError, AppResult};
use crate::http::{QueryParams, field, not_found, parse_json_body, require_targets_db};
use crate::js::{
    f64_to_json, js_round, js_trim, query_time, sql_to_f64, sql_to_json, sql_to_string,
    str_to_number,
};
use crate::state::SharedState;
use crate::validators::{
    REGION_CODES_MAX, is_location_id, parse_area_polygon, parse_h3_cells, parse_location_ids_body,
    parse_months_body, parse_months_param, parse_region_codes, parse_region_codes_body,
};

const AREA_CELL_RES: i64 = 6;
const AREA_CELLS_MAX: usize = 100_000;
const AREA_CELL_REACH_KM: f64 = 4.0;
const KM_PER_DEGREE: f64 = 111.32;

pub fn routes(state: SharedState) -> Router<SharedState> {
    Router::new()
        .route("/api/v1/targets/region/{region_code}", get(region_targets))
        .route("/api/v1/targets/h3", post(h3_targets))
        .route("/api/v1/targets/area", post(area_targets))
        .route("/api/v1/targets/locations", post(locations_targets))
        .route(
            "/api/v1/targets/location/{location_id}",
            get(location_targets),
        )
        .route("/api/v1/targets", any(not_found))
        .route("/api/v1/targets/{*rest}", any(not_found))
        .layer(middleware::from_fn_with_state(state, require_targets_db))
}

pub fn insert_ebd_meta(response: &mut Map<String, Value>, db: &TargetsDb) {
    response.insert("citation".into(), Value::String(db.citation()));
    response.insert(
        "taxonomyVersion".into(),
        db.metadata.taxonomy_version.clone(),
    );
}

pub fn finish_response(
    mut response: Map<String, Value>,
    db: &TargetsDb,
    start: Instant,
) -> Json<Value> {
    insert_ebd_meta(&mut response, db);
    response.insert("queryTime".into(), Value::String(query_time(start)));
    Json(Value::Object(response))
}

pub fn round_frequency(pct: f64) -> f64 {
    if pct >= 1.0 {
        js_round(pct)
    } else if pct >= 0.1 {
        js_round(pct * 10.0) / 10.0
    } else {
        js_round(pct * 100.0) / 100.0
    }
}

pub fn month_index(month: f64) -> Option<usize> {
    (month >= 1.0 && month <= MONTHS as f64 && month.fract() == 0.0).then(|| month as usize - 1)
}

pub fn placeholders(count: usize) -> String {
    vec!["?"; count].join(", ")
}

struct SpeciesMonthRow {
    code: String,
    name: Value,
    sci_name: Value,
    taxon_order: f64,
    month: f64,
    obs: Value,
}

fn read_species_month_rows(
    conn: &Connection,
    sql: &str,
    params: Vec<SqlValue>,
) -> AppResult<Vec<SpeciesMonthRow>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt
        .query_map(params_from_iter(params), |row| {
            Ok(SpeciesMonthRow {
                code: sql_to_string(row.get_ref(0)?),
                name: sql_to_json(row.get_ref(1)?),
                sci_name: sql_to_json(row.get_ref(2)?),
                taxon_order: sql_to_f64(row.get_ref(3)?),
                month: sql_to_f64(row.get_ref(4)?),
                obs: sql_to_json(row.get_ref(5)?),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn read_monthly_samples(
    conn: &Connection,
    sql: &str,
    params: Vec<SqlValue>,
) -> AppResult<Vec<Value>> {
    let mut samples = vec![Value::from(0); MONTHS];
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query(params_from_iter(params))?;
    while let Some(row) = rows.next()? {
        if let Some(i) = month_index(sql_to_f64(row.get_ref(0)?)) {
            samples[i] = sql_to_json(row.get_ref(1)?);
        }
    }
    Ok(samples)
}

fn build_targets_items(
    rows: Vec<SpeciesMonthRow>,
    samples: &[Value],
    months: Option<&[f64]>,
) -> Vec<Value> {
    let in_filter = |month: f64| months.is_none_or(|m| m.contains(&month));
    let filtered_samples: f64 = samples
        .iter()
        .enumerate()
        .filter(|(i, _)| in_filter((i + 1) as f64))
        .map(|(_, count)| crate::js::to_number(Some(count)))
        .sum();

    struct Entry {
        code: String,
        name: Value,
        sci_name: Value,
        taxon_order: f64,
        obs: Vec<Value>,
        filtered_obs: f64,
    }
    let mut entries: Vec<Entry> = Vec::new();
    let mut by_code: HashMap<String, usize> = HashMap::new();
    for row in rows {
        let position = *by_code.entry(row.code.clone()).or_insert_with(|| {
            entries.push(Entry {
                code: row.code.clone(),
                name: row.name.clone(),
                sci_name: row.sci_name.clone(),
                taxon_order: row.taxon_order,
                obs: vec![Value::from(0); MONTHS],
                filtered_obs: 0.0,
            });
            entries.len() - 1
        });
        let entry = &mut entries[position];
        if let Some(i) = month_index(row.month) {
            entry.obs[i] = row.obs.clone();
        }
        if in_filter(row.month) {
            entry.filtered_obs += crate::js::to_number(Some(&row.obs));
        }
    }

    if filtered_samples == 0.0 {
        return Vec::new();
    }

    let mut ranked: Vec<(f64, Entry)> = entries
        .into_iter()
        .filter(|entry| entry.filtered_obs > 0.0)
        .map(|entry| {
            (
                round_frequency((entry.filtered_obs / filtered_samples) * 100.0),
                entry,
            )
        })
        .collect();
    ranked.sort_by(|(fa, a), (fb, b)| {
        fb.partial_cmp(fa)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                b.filtered_obs
                    .partial_cmp(&a.filtered_obs)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| {
                a.taxon_order
                    .partial_cmp(&b.taxon_order)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });
    ranked
        .into_iter()
        .map(|(frequency, entry)| {
            json!({
                "code": entry.code,
                "name": entry.name,
                "sciName": entry.sci_name,
                "frequency": f64_to_json(frequency),
                "obs": entry.obs,
            })
        })
        .collect()
}

fn region_id_subquery(codes: &[String]) -> (String, Vec<SqlValue>) {
    let conditions = codes
        .iter()
        .map(|_| "(code = ? OR code LIKE ?)")
        .collect::<Vec<_>>()
        .join(" OR ");
    let params = codes
        .iter()
        .flat_map(|code| {
            [
                SqlValue::Text(code.clone()),
                SqlValue::Text(format!("{code}-%")),
            ]
        })
        .collect();
    (format!("SELECT id FROM regions WHERE {conditions}"), params)
}

async fn region_targets(
    State(state): State<SharedState>,
    Path(region_code): Path<String>,
    query: QueryParams,
) -> AppResult<Json<Value>> {
    let months = parse_months_param(query.get("months"))?;
    let targets = state.targets.require()?;
    let start = Instant::now();
    let region_codes = parse_region_codes(&region_code)?;
    let (subquery, params) = region_id_subquery(&region_codes);

    let species_sql = format!(
        "SELECT s.code, s.name, s.sci_name, s.taxon_order, rmo.month, SUM(rmo.obs) AS obs
         FROM region_month_obs rmo
         JOIN species s ON s.id = rmo.species_id
         WHERE rmo.region_id IN ({subquery})
         GROUP BY rmo.species_id, rmo.month"
    );
    let samples_sql = format!(
        "SELECT month, SUM(samples) AS samples
         FROM region_month_samples
         WHERE region_id IN ({subquery})
         GROUP BY month"
    );
    let species_params = params.clone();
    let (species_rows, samples) = tokio::try_join!(
        targets.run(move |conn, _| read_species_month_rows(conn, &species_sql, species_params)),
        targets.run(move |conn, _| read_monthly_samples(conn, &samples_sql, params)),
    )?;

    let items = build_targets_items(species_rows, &samples, months.as_deref());
    let mut response = Map::new();
    response.insert("items".into(), Value::Array(items));
    response.insert("samples".into(), Value::Array(samples));
    Ok(finish_response(response, &targets, start))
}

async fn h3_targets(State(state): State<SharedState>, body: Bytes) -> AppResult<Json<Value>> {
    let body = parse_json_body(&body, "Request body must be JSON")?;
    let cells = parse_h3_cells(field(&body, "cells"))?;
    let months = parse_months_body(field(&body, "months"))?;
    let targets = state.targets.require()?;
    let start = Instant::now();

    let refs: Vec<(i64, i64)> = targets
        .run(move |conn, _| {
            let sql = format!(
                "SELECT res, cell_ref FROM h3_cells WHERE h3 IN ({})",
                placeholders(cells.len())
            );
            let mut stmt = conn.prepare(&sql)?;
            let refs = stmt
                .query_map(params_from_iter(cells.iter()), |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(refs)
        })
        .await?;

    cell_targets(&targets, refs, months, start).await
}

fn cell_refs_by_res(refs: &[(i64, i64)]) -> Vec<(i64, String)> {
    let mut by_res: HashMap<i64, Vec<i64>> = HashMap::new();
    for (res, cell_ref) in refs {
        by_res.entry(*res).or_default().push(*cell_ref);
    }
    by_res
        .into_iter()
        .map(|(res, cell_refs)| (res, json!(cell_refs).to_string()))
        .collect()
}

async fn sum_cells(
    targets: &Arc<TargetsDb>,
    key_and_value: &str,
    table: &str,
    refs: &[(i64, i64)],
) -> AppResult<MonthSums> {
    let sql = format!(
        "SELECT {}({key_and_value}) FROM {table}
         WHERE res = ?1 AND cell_ref IN (SELECT value FROM json_each(?2))",
        month_sums::FUNCTION_NAME
    );
    let scans = cell_refs_by_res(refs);
    targets
        .run(move |conn, _| {
            let mut stmt = conn.prepare(&sql)?;
            let mut sums = MonthSums::new();
            for (res, cell_refs) in scans {
                let blob: Vec<u8> = stmt.query_row(params![res, cell_refs], |row| row.get(0))?;
                month_sums::merge(&mut sums, &month_sums::decode(&blob));
            }
            Ok(sums)
        })
        .await
}

fn read_summed_species_rows(
    conn: &Connection,
    sums: &MonthSums,
) -> AppResult<Vec<SpeciesMonthRow>> {
    let observed_ids: Vec<usize> = sums
        .iter()
        .enumerate()
        .filter(|(_, months)| months.iter().any(|obs| *obs > 0))
        .map(|(species_id, _)| species_id)
        .collect();
    let mut stmt = conn.prepare(
        "SELECT id, code, name, sci_name, taxon_order FROM species
         WHERE id IN (SELECT value FROM json_each(?1)) ORDER BY id",
    )?;
    let mut species = stmt.query([json!(observed_ids).to_string()])?;
    let mut rows = Vec::new();
    while let Some(row) = species.next()? {
        let species_id: i64 = row.get(0)?;
        let Some(months) = usize::try_from(species_id).ok().and_then(|id| sums.get(id)) else {
            continue;
        };
        let code = sql_to_string(row.get_ref(1)?);
        let (name, sci_name) = (sql_to_json(row.get_ref(2)?), sql_to_json(row.get_ref(3)?));
        let taxon_order = sql_to_f64(row.get_ref(4)?);
        for (month, obs) in months.iter().enumerate().filter(|(_, obs)| **obs > 0) {
            rows.push(SpeciesMonthRow {
                code: code.clone(),
                name: name.clone(),
                sci_name: sci_name.clone(),
                taxon_order,
                month: (month + 1) as f64,
                obs: json!(obs),
            });
        }
    }
    Ok(rows)
}

async fn cell_targets(
    targets: &Arc<TargetsDb>,
    refs: Vec<(i64, i64)>,
    months: Option<Vec<f64>>,
    start: Instant,
) -> AppResult<Json<Value>> {
    let mut response = Map::new();
    if refs.is_empty() {
        response.insert("items".into(), json!([]));
        response.insert("samples".into(), json!(vec![0; MONTHS]));
        response.insert("cellCount".into(), json!(0));
        return Ok(finish_response(response, targets, start));
    }

    let (obs_sums, sample_sums) = tokio::try_join!(
        sum_cells(targets, "species_id, month, obs", "h3_cell_obs", &refs),
        sum_cells(targets, "0, month, samples", "h3_cell_samples", &refs),
    )?;
    let samples: Vec<Value> = sample_sums
        .first()
        .copied()
        .unwrap_or([0; MONTHS])
        .iter()
        .map(|count| json!(count))
        .collect();
    let species_rows = targets
        .run(move |conn, _| read_summed_species_rows(conn, &obs_sums))
        .await?;

    let items = build_targets_items(species_rows, &samples, months.as_deref());
    response.insert("items".into(), Value::Array(items));
    response.insert("samples".into(), Value::Array(samples));
    response.insert("cellCount".into(), json!(refs.len()));
    Ok(finish_response(response, targets, start))
}

struct CellCenter {
    cell_ref: i64,
    lng: f64,
    lat: f64,
}

fn cell_region_codes(codes: &[String]) -> Vec<String> {
    let mut cell_codes: Vec<String> = Vec::new();
    for code in codes {
        let cell_code = code.splitn(3, '-').take(2).collect::<Vec<_>>().join("-");
        if !cell_codes.contains(&cell_code) {
            cell_codes.push(cell_code);
        }
    }
    cell_codes
}

fn is_point_in_polygon(lng: f64, lat: f64, polygon: &[(f64, f64)]) -> bool {
    let mut inside = false;
    let mut previous = polygon[polygon.len() - 1];
    for &current in polygon {
        let (lng_a, lat_a) = current;
        let (lng_b, lat_b) = previous;
        if (lat_a > lat) != (lat_b > lat)
            && lng < (lng_b - lng_a) * (lat - lat_a) / (lat_b - lat_a) + lng_a
        {
            inside = !inside;
        }
        previous = current;
    }
    inside
}

fn distance_km(from: (f64, f64), to: (f64, f64)) -> f64 {
    let mean_lat = ((from.1 + to.1) / 2.0).to_radians();
    let east = (to.0 - from.0) * mean_lat.cos();
    let north = to.1 - from.1;
    (east * east + north * north).sqrt() * KM_PER_DEGREE
}

fn nearest_cell(point: (f64, f64), cells: &[CellCenter]) -> Option<i64> {
    cells
        .iter()
        .map(|cell| (distance_km(point, (cell.lng, cell.lat)), cell.cell_ref))
        .filter(|(distance, _)| *distance <= AREA_CELL_REACH_KM)
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, cell_ref)| cell_ref)
}

fn cells_in_polygon(polygon: &[(f64, f64)], cells: &[CellCenter]) -> Vec<i64> {
    let inside: Vec<i64> = cells
        .iter()
        .filter(|cell| is_point_in_polygon(cell.lng, cell.lat, polygon))
        .map(|cell| cell.cell_ref)
        .collect();
    if !inside.is_empty() {
        return inside;
    }
    let count = polygon.len() as f64;
    let centroid = (
        polygon.iter().map(|point| point.0).sum::<f64>() / count,
        polygon.iter().map(|point| point.1).sum::<f64>() / count,
    );
    let mut touched: Vec<i64> = Vec::new();
    for point in polygon.iter().copied().chain([centroid]) {
        if let Some(cell_ref) = nearest_cell(point, cells)
            && !touched.contains(&cell_ref)
        {
            touched.push(cell_ref);
        }
    }
    touched
}

fn read_cell_centers(
    conn: &Connection,
    polygon: &[(f64, f64)],
    region_codes: Option<&[String]>,
) -> AppResult<Vec<CellCenter>> {
    let lngs = polygon.iter().map(|point| point.0);
    let lats = polygon.iter().map(|point| point.1);
    let (min_lng, max_lng) = (
        lngs.clone().fold(f64::MAX, f64::min),
        lngs.fold(f64::MIN, f64::max),
    );
    let (min_lat, max_lat) = (
        lats.clone().fold(f64::MAX, f64::min),
        lats.fold(f64::MIN, f64::max),
    );
    let lat_reach = AREA_CELL_REACH_KM / KM_PER_DEGREE;
    let widest_lat = min_lat.abs().max(max_lat.abs()).min(89.0);
    let lng_reach = lat_reach / widest_lat.to_radians().cos();

    let mut params: Vec<SqlValue> = vec![
        SqlValue::Integer(AREA_CELL_RES),
        SqlValue::Real(min_lat - lat_reach),
        SqlValue::Real(max_lat + lat_reach),
        SqlValue::Real(min_lng - lng_reach),
        SqlValue::Real(max_lng + lng_reach),
    ];
    let region_clause = match region_codes {
        Some(codes) => {
            params.extend(codes.iter().flat_map(|code| {
                [
                    SqlValue::Text(code.clone()),
                    SqlValue::Text(format!("{code}-%")),
                ]
            }));
            let conditions =
                vec!["region_code = ? OR region_code LIKE ?"; codes.len()].join(" OR ");
            format!(" AND ({conditions})")
        }
        None => String::new(),
    };
    let sql = format!(
        "SELECT cell_ref, lng, lat FROM h3_cells
         WHERE res = ? AND lat BETWEEN ? AND ? AND lng BETWEEN ? AND ?{region_clause}"
    );
    let mut stmt = conn.prepare(&sql)?;
    let cells = stmt
        .query_map(params_from_iter(params), |row| {
            Ok(CellCenter {
                cell_ref: row.get(0)?,
                lng: row.get(1)?,
                lat: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(cells)
}

async fn area_targets(State(state): State<SharedState>, body: Bytes) -> AppResult<Json<Value>> {
    let body = parse_json_body(&body, "Request body must be JSON")?;
    let polygon = parse_area_polygon(field(&body, "polygon"))?;
    let region_codes =
        parse_region_codes_body(field(&body, "region"))?.map(|codes| cell_region_codes(&codes));
    if region_codes
        .as_ref()
        .is_some_and(|codes| codes.len() > REGION_CODES_MAX)
    {
        return Err(AppError::bad_request(format!(
            "Maximum {REGION_CODES_MAX} region codes allowed"
        )));
    }
    let months = parse_months_body(field(&body, "months"))?;
    let targets = state.targets.require()?;
    let start = Instant::now();

    let cell_refs = targets
        .run(move |conn, _| {
            let cells = read_cell_centers(conn, &polygon, region_codes.as_deref())?;
            Ok(cells_in_polygon(&polygon, &cells))
        })
        .await?;
    if cell_refs.len() > AREA_CELLS_MAX {
        return Err(AppError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "polygon covers too large an area — use an eBird region for areas this large",
        ));
    }
    let refs = cell_refs
        .into_iter()
        .map(|cell_ref| (AREA_CELL_RES, cell_ref))
        .collect();
    cell_targets(&targets, refs, months, start).await
}

async fn location_targets(
    State(state): State<SharedState>,
    Path(location_id): Path<String>,
) -> AppResult<Json<Value>> {
    let location_id = js_trim(&location_id).to_uppercase();
    if !is_location_id(&location_id) {
        return Err(AppError::bad_request("locationId must look like L12345"));
    }
    let targets = state.targets.require()?;
    let start = Instant::now();

    let (items, samples) = targets
        .run(move |conn, _| {
            let exists = conn
                .query_row(r#"select "id" from "hotspots" where "id" = ?"#, [&location_id], |_| Ok(()))
                .optional()?;
            if exists.is_none() {
                return Err(AppError::not_found("Hotspot not found"));
            }
            let mut stmt = conn.prepare(
                r#"select "species"."code", "species"."name", "month_obs"."month", "month_obs"."obs", "month_obs"."samples"
                   from "month_obs" inner join "species" on "species"."id" = "month_obs"."species_id"
                   where "month_obs"."location_id" = ?"#,
            )?;
            let mut rows = stmt.query([&location_id])?;
            let mut samples = vec![Value::Null; MONTHS];
            let mut entries: Vec<(String, Value, Vec<Value>)> = Vec::new();
            let mut by_code: HashMap<String, usize> = HashMap::new();
            while let Some(row) = rows.next()? {
                let code = sql_to_string(row.get_ref(0)?);
                let month = month_index(sql_to_f64(row.get_ref(2)?));
                if let Some(i) = month
                    && samples[i].is_null()
                {
                    samples[i] = sql_to_json(row.get_ref(4)?);
                }
                let position = match by_code.get(&code) {
                    Some(&position) => position,
                    None => {
                        entries.push((code.clone(), sql_to_json(row.get_ref(1)?), vec![Value::from(0); MONTHS]));
                        by_code.insert(code, entries.len() - 1);
                        entries.len() - 1
                    }
                };
                if let Some(i) = month {
                    entries[position].2[i] = sql_to_json(row.get_ref(3)?);
                }
            }
            let items: Vec<Value> =
                entries.into_iter().map(|(code, name, obs)| json!({ "code": code, "name": name, "obs": obs })).collect();
            Ok((items, samples))
        })
        .await?;

    let mut response = Map::new();
    response.insert("items".into(), Value::Array(items));
    response.insert("samples".into(), Value::Array(samples));
    Ok(finish_response(response, &targets, start))
}

async fn locations_targets(
    State(state): State<SharedState>,
    body: Bytes,
) -> AppResult<Json<Value>> {
    let body = parse_json_body(&body, "Request body must be JSON")?;
    let location_ids = parse_location_ids_body(field(&body, "locationIds"))?;
    let months = parse_months_body(field(&body, "months"))?;
    let targets = state.targets.require()?;
    let start = Instant::now();

    let locations = targets
        .run(move |conn, db| {
            let species_names = db.species_names(conn)?;
            let month_clause = months
                .as_ref()
                .map(|m| format!(" AND month IN ({})", placeholders(m.len())))
                .unwrap_or_default();
            let sql = format!(
                "SELECT location_id, group_concat(species_id), group_concat(month), group_concat(obs), group_concat(samples)
                 FROM month_obs WHERE location_id IN ({}){month_clause} GROUP BY location_id",
                placeholders(location_ids.len())
            );
            let params: Vec<SqlValue> = location_ids
                .iter()
                .map(|id| SqlValue::Text(id.clone()))
                .chain(months.iter().flatten().map(|m| SqlValue::Real(*m)))
                .collect();
            let mut stmt = conn.prepare(&sql)?;
            let mut rows = stmt.query(params_from_iter(params))?;
            let mut locations = Map::new();
            while let Some(row) = rows.next()? {
                let location_id = sql_to_string(row.get_ref(0)?);
                let column = |i: usize| row.get_ref(i).map(sql_to_string);
                let (species_col, month_col, obs_col, samples_col) = (column(1)?, column(2)?, column(3)?, column(4)?);
                let species_ids: Vec<&str> = species_col.split(',').collect();
                let months: Vec<&str> = month_col.split(',').collect();
                let obs: Vec<&str> = obs_col.split(',').collect();
                let sample_counts: Vec<&str> = samples_col.split(',').collect();

                let mut samples = vec![Value::Null; MONTHS];
                let mut obs_by_species: Vec<(f64, Vec<Value>)> = Vec::new();
                let mut seen_species: HashMap<u64, usize> = HashMap::new();
                for i in 0..species_ids.len() {
                    let parse = |column: &[&str]| str_to_number(column.get(i).copied().unwrap_or(""));
                    let month = month_index(parse(&months));
                    if let Some(m) = month
                        && samples[m].is_null()
                    {
                        samples[m] = f64_to_json(parse(&sample_counts));
                    }
                    let species_id = parse(&species_ids);
                    let position = *seen_species.entry(species_id.to_bits()).or_insert_with(|| {
                        obs_by_species.push((species_id, vec![Value::from(0); MONTHS]));
                        obs_by_species.len() - 1
                    });
                    if let Some(m) = month {
                        obs_by_species[position].1[m] = f64_to_json(parse(&obs));
                    }
                }

                let items: Vec<Value> = obs_by_species
                    .into_iter()
                    .filter_map(|(species_id, obs)| {
                        let species = species_names.get(&(species_id as i64)).filter(|_| species_id.fract() == 0.0)?;
                        Some(json!({ "code": species.code.as_ref(), "name": species.name.as_ref(), "obs": obs }))
                    })
                    .collect();
                locations.insert(location_id, json!({ "items": items, "samples": samples }));
            }
            Ok(locations)
        })
        .await?;

    let mut response = Map::new();
    response.insert("locations".into(), Value::Object(locations));
    Ok(finish_response(response, &targets, start))
}

pub fn unique_region_codes<'a>(codes: impl Iterator<Item = &'a Option<String>>) -> Vec<String> {
    let mut seen = HashSet::new();
    codes
        .flatten()
        .filter(|code| seen.insert(code.as_str()))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_frequency_matches_js() {
        assert_eq!(round_frequency(12.5), 13.0);
        assert_eq!(round_frequency(0.55), 0.6);
        assert_eq!(round_frequency(0.0149), 0.01);
    }

    #[test]
    fn cell_regions_stop_at_subnational1() {
        let codes = ["US-CA", "US-AZ-013", "US-AZ-019", "CR"].map(String::from);
        assert_eq!(cell_region_codes(&codes), vec!["US-CA", "US-AZ", "CR"]);
    }

    #[test]
    fn cell_refs_group_by_resolution() {
        let mut groups = cell_refs_by_res(&[(6, 3), (4, 7), (6, 1)]);
        groups.sort();
        assert_eq!(
            groups,
            vec![(4, "[7]".to_string()), (6, "[3,1]".to_string())]
        );
    }

    #[test]
    fn polygon_selects_cells_by_center() {
        let cell = |cell_ref: i64, lng: f64, lat: f64| CellCenter { cell_ref, lng, lat };
        let cells = vec![
            cell(1, -84.0, 10.0),
            cell(2, -83.9, 10.0),
            cell(3, -80.0, 10.0),
        ];
        let square = [
            (-84.05, 9.95),
            (-83.85, 9.95),
            (-83.85, 10.05),
            (-84.05, 10.05),
        ];
        assert_eq!(cells_in_polygon(&square, &cells), vec![1, 2]);

        let sliver = [(-84.012, 10.011), (-84.011, 10.011), (-84.011, 10.012)];
        assert_eq!(cells_in_polygon(&sliver, &cells), vec![1]);

        let open_ocean = [(-90.0, 0.0), (-89.99, 0.0), (-89.99, 0.01)];
        assert!(cells_in_polygon(&open_ocean, &cells).is_empty());
    }

    #[test]
    fn targets_items_filter_and_rank() {
        let row = |code: &str, taxon: f64, month: f64, obs: i64| SpeciesMonthRow {
            code: code.into(),
            name: json!(code),
            sci_name: json!(code),
            taxon_order: taxon,
            month,
            obs: json!(obs),
        };
        let mut samples = vec![json!(0); 12];
        samples[0] = json!(10);
        samples[1] = json!(10);
        let rows = vec![
            row("b", 2.0, 1.0, 5),
            row("a", 1.0, 1.0, 5),
            row("c", 3.0, 2.0, 9),
            row("a", 1.0, 2.0, 1),
        ];
        let items = build_targets_items(rows, &samples, Some(&[1.0]));
        let codes: Vec<&str> = items.iter().map(|i| i["code"].as_str().unwrap()).collect();
        assert_eq!(codes, vec!["a", "b"]);
        assert_eq!(items[0]["frequency"], json!(50));
        assert_eq!(items[0]["obs"][1], json!(1));
        assert!(
            build_targets_items(vec![row("a", 1.0, 3.0, 1)], &samples, Some(&[3.0])).is_empty()
        );
    }
}
