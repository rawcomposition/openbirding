use rusqlite::functions::{Aggregate, Context, FunctionFlags};
use rusqlite::{Connection, Result};

pub const MONTHS: usize = 12;
pub const FUNCTION_NAME: &str = "sum_by_key_month";

const KEY_LIMIT: usize = 1 << 20;
const VALUE_BYTES: usize = size_of::<i64>();

pub type MonthSums = Vec<[i64; MONTHS]>;

struct SumByKeyMonth;

impl Aggregate<MonthSums, Vec<u8>> for SumByKeyMonth {
    fn init(&self, _: &mut Context<'_>) -> Result<MonthSums> {
        Ok(MonthSums::new())
    }

    fn step(&self, ctx: &mut Context<'_>, sums: &mut MonthSums) -> Result<()> {
        let (key, month, value): (i64, i64, i64) = (ctx.get(0)?, ctx.get(1)?, ctx.get(2)?);
        let Some(key) = usize::try_from(key).ok().filter(|key| *key < KEY_LIMIT) else {
            return Ok(());
        };
        let Some(month) = usize::try_from(month - 1)
            .ok()
            .filter(|month| *month < MONTHS)
        else {
            return Ok(());
        };
        if key >= sums.len() {
            sums.resize(key + 1, [0; MONTHS]);
        }
        sums[key][month] += value;
        Ok(())
    }

    fn finalize(&self, _: &mut Context<'_>, sums: Option<MonthSums>) -> Result<Vec<u8>> {
        Ok(sums
            .unwrap_or_default()
            .iter()
            .flatten()
            .flat_map(|value| value.to_le_bytes())
            .collect())
    }
}

pub fn register(conn: &Connection) -> Result<()> {
    conn.create_aggregate_function(
        FUNCTION_NAME,
        3,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        SumByKeyMonth,
    )
}

pub fn decode(blob: &[u8]) -> MonthSums {
    let (values, _) = blob.as_chunks::<VALUE_BYTES>();
    let (keys, _) = values.as_chunks::<MONTHS>();
    keys.iter()
        .map(|months| months.map(i64::from_le_bytes))
        .collect()
}

pub fn merge(into: &mut MonthSums, other: &MonthSums) {
    if other.len() > into.len() {
        into.resize(other.len(), [0; MONTHS]);
    }
    for (total, part) in into.iter_mut().zip(other) {
        for (total_month, part_month) in total.iter_mut().zip(part) {
            *total_month += part_month;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums_by_key_and_month_without_grouping() {
        let conn = Connection::open_in_memory().unwrap();
        register(&conn).unwrap();
        conn.execute_batch(
            "CREATE TABLE obs (species_id INTEGER, month INTEGER, obs INTEGER);
             INSERT INTO obs VALUES (2, 1, 5), (2, 1, 7), (2, 12, 1), (0, 3, 4), (9, 13, 100), (-1, 1, 100);",
        )
        .unwrap();
        let query = format!("SELECT {FUNCTION_NAME}(species_id, month, obs) FROM obs");
        let blob: Vec<u8> = conn.query_row(&query, [], |row| row.get(0)).unwrap();
        let sums = decode(&blob);
        assert_eq!(sums.len(), 3);
        assert_eq!(sums[2][0], 12);
        assert_eq!(sums[2][11], 1);
        assert_eq!(sums[0][2], 4);
        assert_eq!(sums[1], [0; MONTHS]);

        let empty: Vec<u8> = conn
            .query_row(&format!("{query} WHERE species_id > 100"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(decode(&empty).is_empty());
    }

    #[test]
    fn merge_grows_to_the_longer_side() {
        let mut total: MonthSums = vec![[1; MONTHS]];
        merge(&mut total, &vec![[2; MONTHS], [3; MONTHS]]);
        assert_eq!(total, vec![[3; MONTHS], [3; MONTHS]]);
    }
}
