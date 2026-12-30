//! `sql-kai diff` — read-only сопоставление результатов двух запросов или
//! JSON-снимков (`sql-kai q --json`).
//!
//! Онлайн-режим строго read-only (`BEGIN READ ONLY`, без `--write`) и выполняет
//! запросы последовательно, чтобы не нагружать БД двумя тяжёлыми запросами
//! одновременно. Чувствительные колонки (`redact::is_sensitive_column`) по
//! умолчанию сравниваются по SHA-256 канонического значения и в вывод попадают
//! только как `[redacted]` / `[redacted:changed]`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Args;
use serde::Serialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use sql_kai_lib::db;
use sql_kai_lib::error::AppError;

use crate::{broker_client, envelope, output, redact, session};

const REDACTED_CHANGED: &str = "[redacted:changed]";
const MAX_ROWS_CAP: usize = 100_000;

fn parse_max_rows(s: &str) -> Result<usize, String> {
    let n: usize = s
        .parse()
        .map_err(|_| format!("ожидалось целое число 1..={MAX_ROWS_CAP}"))?;
    if !(1..=MAX_ROWS_CAP).contains(&n) {
        return Err(format!(
            "значение должно быть в диапазоне 1..={MAX_ROWS_CAP} (потолок сервера сессий)"
        ));
    }
    Ok(n)
}

#[derive(Args)]
pub struct DiffArgs {
    /// JSON-снимок левой стороны (вывод `sql-kai q --json` или `{columns, rows}`)
    #[arg(long, value_name = "FILE", conflicts_with_all = ["left", "left_sql", "left_file"])]
    pub(crate) left_json: Option<PathBuf>,
    /// JSON-снимок правой стороны (вывод `sql-kai q --json` или `{columns, rows}`)
    #[arg(long, value_name = "FILE", conflicts_with_all = ["right", "right_sql", "right_file"])]
    pub(crate) right_json: Option<PathBuf>,
    /// Общий профиль для обеих сторон (когда не заданы --left / --right)
    #[arg(long, value_name = "ALIAS")]
    pub(crate) alias: Option<String>,
    /// Профиль левой стороны (если --right не задан, используется и для правой)
    #[arg(long, value_name = "ALIAS")]
    pub(crate) left: Option<String>,
    /// SQL левой стороны
    #[arg(long, value_name = "SQL", conflicts_with = "left_file")]
    pub(crate) left_sql: Option<String>,
    /// Файл с SQL левой стороны
    #[arg(long, value_name = "FILE")]
    pub(crate) left_file: Option<PathBuf>,
    /// Профиль правой стороны
    #[arg(long, value_name = "ALIAS")]
    pub(crate) right: Option<String>,
    /// SQL правой стороны
    #[arg(long, value_name = "SQL", conflicts_with = "right_file")]
    pub(crate) right_sql: Option<String>,
    /// Файл с SQL правой стороны
    #[arg(long, value_name = "FILE")]
    pub(crate) right_file: Option<PathBuf>,
    /// Ключевые колонки для построчного сопоставления (через запятую)
    #[arg(long, value_delimiter = ',', value_name = "COL1,COL2")]
    pub(crate) key: Vec<String>,
    /// Сравнивать только общие колонки (пропуская несовпадающие с предупреждением)
    #[arg(long)]
    pub(crate) common_columns: bool,
    /// Максимум строк на сторону в онлайн-режиме (1..=100000)
    #[arg(long, default_value_t = 1000, value_name = "N", value_parser = parse_max_rows)]
    pub(crate) max_rows: usize,
    /// Максимум расхождений в выводе (0 — без лимита)
    #[arg(long, default_value_t = 50, value_name = "N")]
    pub(crate) max_diffs: usize,
    /// Не ходить через GUI/holder — всегда своя одноразовая сессия
    #[arg(long)]
    pub(crate) local: bool,
    /// Не переиспользовать ssh-туннель (без ControlMaster)
    #[arg(long)]
    pub(crate) no_mux: bool,
    /// Env-переменная с паролем БД (обход vault)
    #[arg(long, value_name = "VAR")]
    pub(crate) password_env: Option<String>,
    /// Взять пароль БД из sec (ключ <имя>/DB_PASSWORD)
    #[arg(long)]
    pub(crate) from_sec: bool,
    /// Ключ sec для пароля (proj/KEY); включает --from-sec
    #[arg(long, value_name = "PROJ/KEY")]
    pub(crate) sec_key: Option<String>,
    /// Не маскировать чувствительные колонки (password/secret/*_token/*_key)
    #[arg(long)]
    pub(crate) no_redact: bool,
    /// JSON-вывод в конверте {v, command, exit, data, warning?, error}
    #[arg(long)]
    pub(crate) json: bool,
    /// Показать, куда подключились
    #[arg(short, long)]
    pub(crate) verbose: bool,
}

enum SideSource {
    Json(PathBuf),
    Online { alias: String, sql: String },
}

#[derive(Debug, Clone)]
pub(crate) struct DiffTable {
    pub(crate) columns: Vec<String>,
    pub(crate) rows: Vec<Vec<Value>>,
    pub(crate) truncated: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct DiffOptions {
    pub(crate) key_columns: Vec<String>,
    pub(crate) common_columns: bool,
    pub(crate) max_diffs: usize,
    pub(crate) redact: bool,
}

impl Default for DiffOptions {
    fn default() -> Self {
        Self {
            key_columns: Vec::new(),
            common_columns: false,
            max_diffs: 50,
            redact: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CellChange {
    pub(crate) column: String,
    pub(crate) left: Value,
    pub(crate) right: Value,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChangedRow {
    pub(crate) key: Map<String, Value>,
    pub(crate) changes: Vec<CellChange>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DiffReport {
    pub(crate) equal: bool,
    pub(crate) incomplete: bool,
    pub(crate) mode: &'static str,
    pub(crate) columns: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) key: Vec<String>,
    pub(crate) left_rows: usize,
    pub(crate) right_rows: usize,
    pub(crate) matched: usize,
    pub(crate) changed_count: usize,
    pub(crate) only_left_count: usize,
    pub(crate) only_right_count: usize,
    pub(crate) diffs_truncated: bool,
    pub(crate) changed: Vec<ChangedRow>,
    pub(crate) only_left: Vec<Map<String, Value>>,
    pub(crate) only_right: Vec<Map<String, Value>>,
}

#[derive(Debug, Clone)]
pub(crate) struct DiffOutcome {
    pub(crate) report: DiffReport,
    pub(crate) warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CellFingerprint {
    Null,
    Raw(String),
    SensitiveHash([u8; 32]),
}

fn read_sql_file(path: &Path) -> Result<String, AppError> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        let message = format!("чтение {}: {e}", path.display());
        if e.kind() == std::io::ErrorKind::NotFound {
            AppError::NotFound(message)
        } else {
            AppError::Msg(message)
        }
    })?;
    if text.trim().is_empty() {
        return Err(AppError::Usage(format!("файл {} пуст", path.display())));
    }
    Ok(text)
}

fn resolve_sides(a: &DiffArgs) -> Result<(SideSource, SideSource), AppError> {
    let left = if let Some(path) = &a.left_json {
        SideSource::Json(path.clone())
    } else if a.left_sql.is_some() || a.left_file.is_some() {
        let alias = a.left.clone().or_else(|| a.alias.clone()).ok_or_else(|| {
            AppError::Usage(
                "для левого запроса укажи профиль: --left <alias> или --alias <alias>".into(),
            )
        })?;
        let sql = match (&a.left_sql, &a.left_file) {
            (Some(s), _) => {
                if s.trim().is_empty() {
                    return Err(AppError::Usage("пустой --left-sql".into()));
                }
                s.clone()
            }
            (None, Some(f)) => read_sql_file(f)?,
            (None, None) => unreachable!(),
        };
        SideSource::Online { alias, sql }
    } else {
        return Err(AppError::Usage(
            "укажи левую сторону: --left-json <file> или --left <alias> --left-sql <SQL> / --left-file <file>"
                .into(),
        ));
    };

    let right = if let Some(path) = &a.right_json {
        SideSource::Json(path.clone())
    } else if a.right_sql.is_some() || a.right_file.is_some() {
        let alias = a
            .right
            .clone()
            .or_else(|| a.left.clone())
            .or_else(|| a.alias.clone())
            .ok_or_else(|| {
                AppError::Usage(
                    "для правого запроса укажи профиль: --right <alias>, --left <alias> или --alias <alias>"
                        .into(),
                )
            })?;
        let sql = match (&a.right_sql, &a.right_file) {
            (Some(s), _) => {
                if s.trim().is_empty() {
                    return Err(AppError::Usage("пустой --right-sql".into()));
                }
                s.clone()
            }
            (None, Some(f)) => read_sql_file(f)?,
            (None, None) => unreachable!(),
        };
        SideSource::Online { alias, sql }
    } else {
        return Err(AppError::Usage(
            "укажи правую сторону: --right-json <file> или --right <alias> --right-sql <SQL> / --right-file <file>"
                .into(),
        ));
    };

    Ok((left, right))
}

/// Читает JSON-снимок из файла (конверт `sql-kai q --json` или сырой
/// `{columns, rows, truncated}`).
pub(crate) fn load_json_table(path: &Path) -> Result<DiffTable, AppError> {
    let raw = std::fs::read_to_string(path).map_err(|e| {
        let message = format!("чтение {}: {e}", path.display());
        if e.kind() == std::io::ErrorKind::NotFound {
            AppError::NotFound(message)
        } else {
            AppError::Msg(message)
        }
    })?;
    parse_json_table(&raw, &path.display().to_string())
}

/// Разбирает JSON-снимок (`sql-kai q --json` или `{columns, rows, truncated}`).
/// Если в конверте `error` не `null`, честно возвращает `Usage`, не сравнивая `null`.
pub(crate) fn parse_json_table(raw: &str, label: &str) -> Result<DiffTable, AppError> {
    let root: Value = serde_json::from_str(raw)
        .map_err(|e| AppError::Usage(format!("{label}: некорректный JSON ({e})")))?;
    let obj = root
        .as_object()
        .ok_or_else(|| AppError::Usage(format!("{label}: ожидался JSON-объект")))?;

    let is_envelope =
        obj.contains_key("v") || obj.contains_key("error") || obj.contains_key("data");
    let target = if is_envelope {
        if let Some(err) = obj.get("error") {
            if !err.is_null() {
                let kind = err.get("kind").and_then(Value::as_str).unwrap_or("error");
                let msg = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("неизвестная ошибка");
                return Err(AppError::Usage(format!(
                    "{label}: снимок содержит отказ ({kind}): {msg}"
                )));
            }
        }
        let data = obj
            .get("data")
            .filter(|v| !v.is_null())
            .ok_or_else(|| AppError::Usage(format!("{label}: в конверте отсутствует data")))?;
        if let Some(results) = data.get("results").and_then(Value::as_array) {
            pick_result_from_slice(results, label)?
        } else if data.get("columns").is_some() && data.get("rows").is_some() {
            data
        } else {
            return Err(AppError::Usage(format!(
                "{label}: ожидался .data.results[0] или {{columns, rows}}"
            )));
        }
    } else if obj.contains_key("columns") && obj.contains_key("rows") {
        &root
    } else {
        return Err(AppError::Usage(format!(
            "{label}: ожидался конверт `sql-kai q --json` или {{columns, rows}}"
        )));
    };

    parse_result_value(target, label)
}

fn pick_result_from_slice<'a>(results: &'a [Value], label: &str) -> Result<&'a Value, AppError> {
    if results.is_empty() {
        return Err(AppError::Usage(format!(
            "{label}: массив .data.results пуст"
        )));
    }
    let with_cols: Vec<&Value> = results
        .iter()
        .filter(|r| {
            r.get("columns")
                .and_then(Value::as_array)
                .is_some_and(|c| !c.is_empty())
        })
        .collect();
    match with_cols.len() {
        0 => Err(AppError::Usage(format!(
            "{label}: результат не содержит колонок (возможно, это не SELECT)"
        ))),
        1 => Ok(with_cols[0]),
        n => Err(AppError::Usage(format!(
            "{label}: найдено {n} наборов результатов с колонками — diff сравнивает один SELECT на сторону"
        ))),
    }
}

fn parse_result_value(val: &Value, label: &str) -> Result<DiffTable, AppError> {
    let obj = val
        .as_object()
        .ok_or_else(|| AppError::Usage(format!("{label}: результат не является JSON-объектом")))?;
    let cols_arr = obj
        .get("columns")
        .and_then(Value::as_array)
        .ok_or_else(|| AppError::Usage(format!("{label}: отсутствует массив columns")))?;
    let mut columns = Vec::with_capacity(cols_arr.len());
    for c in cols_arr {
        let name = c
            .as_str()
            .ok_or_else(|| AppError::Usage(format!("{label}: имя колонки не строка")))?;
        columns.push(name.to_string());
    }
    if columns.is_empty() {
        return Err(AppError::Usage(format!(
            "{label}: результат не содержит колонок (возможно, это не SELECT)"
        )));
    }
    let rows_arr = obj
        .get("rows")
        .and_then(Value::as_array)
        .ok_or_else(|| AppError::Usage(format!("{label}: отсутствует массив rows")))?;
    let mut rows = Vec::with_capacity(rows_arr.len());
    for (idx, r) in rows_arr.iter().enumerate() {
        let cells = r
            .as_array()
            .ok_or_else(|| AppError::Usage(format!("{label}: строка #{idx} не массив")))?;
        if cells.len() != columns.len() {
            return Err(AppError::Usage(format!(
                "{label}: в строке #{idx} {} ячеек, ожидалось {}",
                cells.len(),
                columns.len()
            )));
        }
        rows.push(cells.clone());
    }
    let truncated = match obj.get("truncated") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err(AppError::Usage(format!(
                "{label}: поле truncated должно быть bool"
            )));
        }
    };
    Ok(DiffTable {
        columns,
        rows,
        truncated,
    })
}

/// Точная десятичная нормализация JSON-числа без конвертации в `f64`
/// (из-за `serde_json/arbitrary_precision` токены `1`, `1.00`, `1e0` хранятся
/// по-разному, а большие INT8/NUMERIC нельзя округлять через float).
/// Все равные числа приводятся к единственной канонической форме `±d(.ddd)?e<exp>`,
/// все нули (`0`, `-0.0`, `0e5`) — к `"0"`.
fn normalize_json_number(raw: &str) -> String {
    let (neg, rest) = match raw.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, raw.strip_prefix('+').unwrap_or(raw)),
    };
    let (mantissa, exp_str) = match rest.find(['e', 'E']) {
        Some(i) => (&rest[..i], Some(&rest[i + 1..])),
        None => (rest, None),
    };
    let exp: i128 = match exp_str {
        Some(s) => match s.parse::<i128>() {
            Ok(v) => v,
            Err(_) => return raw.to_string(),
        },
        None => 0,
    };
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((i, f)) => (i, f),
        None => (mantissa, ""),
    };
    if (int_part.is_empty() && frac_part.is_empty())
        || !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return raw.to_string();
    }

    let mut digits = String::with_capacity(int_part.len() + frac_part.len());
    digits.push_str(int_part);
    digits.push_str(frac_part);

    let Some(first_nz) = digits.bytes().position(|b| b != b'0') else {
        return "0".to_string();
    };
    let last_nz = digits.bytes().rposition(|b| b != b'0').unwrap();
    let sig = &digits[first_nz..=last_nz];
    let Some(norm_exp) = (int_part.len() as i128)
        .checked_sub(1)
        .and_then(|v| v.checked_sub(first_nz as i128))
        .and_then(|v| v.checked_add(exp))
    else {
        return raw.to_string();
    };

    let sign = if neg { "-" } else { "" };
    if sig.len() == 1 {
        format!("{sign}{sig}e{norm_exp}")
    } else {
        format!("{sign}{}.{}e{norm_exp}", &sig[..1], &sig[1..])
    }
}

/// Каноническая сериализация JSON-значения с отсортированными ключами объектов
/// и десятичной нормализацией чисел.
fn canonical_json(v: &Value) -> String {
    match v {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by_key(|(a, _)| *a);
            let mut out = String::from("{");
            for (i, (k, val)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).expect("string serializes"));
                out.push(':');
                out.push_str(&canonical_json(val));
            }
            out.push('}');
            out
        }
        Value::Array(arr) => {
            let mut out = String::from("[");
            for (i, val) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&canonical_json(val));
            }
            out.push(']');
            out
        }
        Value::Number(n) => normalize_json_number(&n.to_string()),
        _ => serde_json::to_string(v).expect("json scalar serializes"),
    }
}

fn cell_fingerprint(val: &Value, sensitive: bool) -> CellFingerprint {
    if val.is_null() {
        return CellFingerprint::Null;
    }
    let canon = canonical_json(val);
    if sensitive {
        let mut hasher = Sha256::new();
        hasher.update(canon.as_bytes());
        CellFingerprint::SensitiveHash(hasher.finalize().into())
    } else {
        CellFingerprint::Raw(canon)
    }
}

fn display_cell(val: &Value, sensitive: bool) -> Value {
    if sensitive && !val.is_null() {
        Value::String(redact::REDACTED.to_string())
    } else {
        val.clone()
    }
}

fn display_changed_pair(left: &Value, right: &Value, sensitive: bool) -> (Value, Value) {
    if !sensitive {
        return (left.clone(), right.clone());
    }
    match (left.is_null(), right.is_null()) {
        (true, false) => (Value::Null, Value::String(redact::REDACTED.to_string())),
        (false, true) => (Value::String(redact::REDACTED.to_string()), Value::Null),
        (false, false) => (
            Value::String(redact::REDACTED.to_string()),
            Value::String(REDACTED_CHANGED.to_string()),
        ),
        (true, true) => (Value::Null, Value::Null),
    }
}

fn check_unique_columns(cols: &[String], side: &str) -> Result<(), AppError> {
    let mut seen = HashSet::with_capacity(cols.len());
    for c in cols {
        if !seen.insert(c.as_str()) {
            return Err(AppError::Usage(format!(
                "{side}: повторяется колонка `{c}` — задай уникальные алиасы через AS"
            )));
        }
    }
    Ok(())
}

fn build_row_map(columns: &[String], row: &[&Value], sensitive: &[bool]) -> Map<String, Value> {
    let mut map = Map::with_capacity(columns.len());
    for (i, col) in columns.iter().enumerate() {
        map.insert(col.clone(), display_cell(row[i], sensitive[i]));
    }
    map
}

fn build_key_map(
    columns: &[String],
    key_indices: &[usize],
    row: &[&Value],
    sensitive: &[bool],
) -> Map<String, Value> {
    let mut map = Map::with_capacity(key_indices.len());
    for &idx in key_indices {
        map.insert(columns[idx].clone(), display_cell(row[idx], sensitive[idx]));
    }
    map
}

fn format_value_inline(v: &Value) -> String {
    match v {
        Value::Null => "NULL".to_string(),
        Value::String(s) if s.is_empty() || s == "NULL" => {
            serde_json::to_string(v).unwrap_or_else(|_| format!("\"{s}\""))
        }
        Value::String(s) => s.clone(),
        _ => serde_json::to_string(v).unwrap_or_else(|_| v.to_string()),
    }
}

fn format_change_pair(left: &Value, right: &Value) -> (String, String) {
    let quote_strings = std::mem::discriminant(left) != std::mem::discriminant(right)
        && !left.is_null()
        && !right.is_null();
    let fmt = |v: &Value| {
        if quote_strings && v.is_string() {
            serde_json::to_string(v).unwrap_or_else(|_| format_value_inline(v))
        } else {
            format_value_inline(v)
        }
    };
    (fmt(left), fmt(right))
}

fn format_key_inline(key_map: &Map<String, Value>) -> String {
    key_map
        .iter()
        .map(|(k, v)| format!("{k}={}", format_value_inline(v)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Чистое ядро сравнения двух таблиц — тестируется без БД и без I/O.
pub(crate) fn compute_diff(
    left: &DiffTable,
    right: &DiffTable,
    opts: &DiffOptions,
) -> Result<DiffOutcome, AppError> {
    check_unique_columns(&left.columns, "левая сторона")?;
    check_unique_columns(&right.columns, "правая сторона")?;

    let right_idx_map: HashMap<&str, usize> = right
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| (c.as_str(), i))
        .collect();
    let left_set: HashSet<&str> = left.columns.iter().map(String::as_str).collect();

    let only_left_cols: Vec<&str> = left
        .columns
        .iter()
        .map(String::as_str)
        .filter(|c| !right_idx_map.contains_key(c))
        .collect();
    let only_right_cols: Vec<&str> = right
        .columns
        .iter()
        .map(String::as_str)
        .filter(|c| !left_set.contains(c))
        .collect();

    let mut warnings = Vec::new();
    if !only_left_cols.is_empty() || !only_right_cols.is_empty() {
        let mut parts = Vec::new();
        if !only_left_cols.is_empty() {
            parts.push(format!("только слева: {}", only_left_cols.join(", ")));
        }
        if !only_right_cols.is_empty() {
            parts.push(format!("только справа: {}", only_right_cols.join(", ")));
        }
        let summary = parts.join("; ");
        if !opts.common_columns {
            return Err(AppError::Usage(format!(
                "колонки не совпадают ({summary}) — добавь --common-columns для сравнения общих колонок"
            )));
        }
        warnings.push(format!("пропущены несовпадающие колонки ({summary})"));
    }

    // Общие колонки всегда в порядке левой стороны
    let mut columns = Vec::new();
    let mut left_proj = Vec::new();
    let mut right_proj = Vec::new();
    for (li, col) in left.columns.iter().enumerate() {
        if let Some(&ri) = right_idx_map.get(col.as_str()) {
            columns.push(col.clone());
            left_proj.push(li);
            right_proj.push(ri);
        }
    }
    if columns.is_empty() {
        return Err(AppError::Usage(
            "нет общих колонок между левой и правой стороной".into(),
        ));
    }

    let col_idx_map: HashMap<&str, usize> = columns
        .iter()
        .enumerate()
        .map(|(i, c)| (c.as_str(), i))
        .collect();

    let mut key_columns = Vec::with_capacity(opts.key_columns.len());
    let mut key_indices = Vec::with_capacity(opts.key_columns.len());
    let mut seen_keys = HashSet::new();
    for raw_k in &opts.key_columns {
        let k = raw_k.trim();
        if k.is_empty() {
            return Err(AppError::Usage("пустое имя колонки в --key".into()));
        }
        if !seen_keys.insert(k.to_string()) {
            return Err(AppError::Usage(format!(
                "колонка `{k}` указана в --key больше одного раза"
            )));
        }
        let Some(&idx) = col_idx_map.get(k) else {
            return Err(AppError::Usage(format!(
                "ключевая колонка `{k}` отсутствует в сравниваемых колонках (доступны: {})",
                columns.join(", ")
            )));
        };
        key_columns.push(k.to_string());
        key_indices.push(idx);
    }

    let sensitive: Vec<bool> = columns
        .iter()
        .map(|c| opts.redact && redact::is_sensitive_column(c))
        .collect();

    // Проекция строк на выбранный порядок колонок + учёт реально замаскированных колонок
    let mut sensitive_touched = vec![false; columns.len()];
    fn project_rows<'a>(
        src: &'a [Vec<Value>],
        proj: &[usize],
        sensitive: &[bool],
        touched: &mut [bool],
    ) -> Vec<Vec<&'a Value>> {
        src.iter()
            .map(|row| {
                proj.iter()
                    .enumerate()
                    .map(|(ci, &src_idx)| {
                        let v = &row[src_idx];
                        if sensitive[ci] && !v.is_null() {
                            touched[ci] = true;
                        }
                        v
                    })
                    .collect()
            })
            .collect()
    }

    let left_rows = project_rows(&left.rows, &left_proj, &sensitive, &mut sensitive_touched);
    let right_rows = project_rows(&right.rows, &right_proj, &sensitive, &mut sensitive_touched);

    let redacted_cols: Vec<&str> = columns
        .iter()
        .enumerate()
        .filter(|(i, _)| sensitive_touched[*i])
        .map(|(_, c)| c.as_str())
        .collect();
    if !redacted_cols.is_empty() {
        warnings.push(format!(
            "маскированы чувствительные колонки: {} (сравнение по хэшу; показать: --no-redact)",
            redacted_cols.join(", ")
        ));
    }

    let incomplete = left.truncated || right.truncated;
    if left.truncated {
        warnings.push(format!(
            "левая выборка усечена на {} строк — результат сравнения неполный",
            left.rows.len()
        ));
    }
    if right.truncated {
        warnings.push(format!(
            "правая выборка усечена на {} строк — результат сравнения неполный",
            right.rows.len()
        ));
    }

    let limit = if opts.max_diffs == 0 {
        usize::MAX
    } else {
        opts.max_diffs
    };

    let mut matched = 0usize;
    let mut changed_count = 0usize;
    let mut only_left_count = 0usize;
    let mut only_right_count = 0usize;
    let mut changed = Vec::new();
    let mut only_left = Vec::new();
    let mut only_right = Vec::new();

    let mode = if !key_indices.is_empty() {
        let mut left_by_key: HashMap<Vec<CellFingerprint>, usize> =
            HashMap::with_capacity(left_rows.len());
        for (ri, row) in left_rows.iter().enumerate() {
            let kfp: Vec<CellFingerprint> = key_indices
                .iter()
                .map(|&ci| cell_fingerprint(row[ci], sensitive[ci]))
                .collect();
            if left_by_key.insert(kfp, ri).is_some() {
                let km = build_key_map(&columns, &key_indices, row, &sensitive);
                return Err(AppError::Usage(format!(
                    "дубликат ключа слева ({}) — расширь --key или сравни без --key",
                    format_key_inline(&km)
                )));
            }
        }

        let mut right_by_key: HashMap<Vec<CellFingerprint>, usize> =
            HashMap::with_capacity(right_rows.len());
        for (ri, row) in right_rows.iter().enumerate() {
            let kfp: Vec<CellFingerprint> = key_indices
                .iter()
                .map(|&ci| cell_fingerprint(row[ci], sensitive[ci]))
                .collect();
            if right_by_key.insert(kfp, ri).is_some() {
                let km = build_key_map(&columns, &key_indices, row, &sensitive);
                return Err(AppError::Usage(format!(
                    "дубликат ключа справа ({}) — расширь --key или сравни без --key",
                    format_key_inline(&km)
                )));
            }
        }

        for row in &left_rows {
            let kfp: Vec<CellFingerprint> = key_indices
                .iter()
                .map(|&ci| cell_fingerprint(row[ci], sensitive[ci]))
                .collect();
            if let Some(&r_idx) = right_by_key.get(&kfp) {
                let r_row = &right_rows[r_idx];
                let mut cell_changes = Vec::new();
                for ci in 0..columns.len() {
                    let lfp = cell_fingerprint(row[ci], sensitive[ci]);
                    let rfp = cell_fingerprint(r_row[ci], sensitive[ci]);
                    if lfp != rfp {
                        let (l_disp, r_disp) =
                            display_changed_pair(row[ci], r_row[ci], sensitive[ci]);
                        cell_changes.push(CellChange {
                            column: columns[ci].clone(),
                            left: l_disp,
                            right: r_disp,
                        });
                    }
                }
                if cell_changes.is_empty() {
                    matched += 1;
                } else {
                    changed_count += 1;
                    if changed.len() + only_left.len() + only_right.len() < limit {
                        changed.push(ChangedRow {
                            key: build_key_map(&columns, &key_indices, row, &sensitive),
                            changes: cell_changes,
                        });
                    }
                }
            } else {
                only_left_count += 1;
                if changed.len() + only_left.len() + only_right.len() < limit {
                    only_left.push(build_row_map(&columns, row, &sensitive));
                }
            }
        }

        for row in &right_rows {
            let kfp: Vec<CellFingerprint> = key_indices
                .iter()
                .map(|&ci| cell_fingerprint(row[ci], sensitive[ci]))
                .collect();
            if !left_by_key.contains_key(&kfp) {
                only_right_count += 1;
                if changed.len() + only_left.len() + only_right.len() < limit {
                    only_right.push(build_row_map(&columns, row, &sensitive));
                }
            }
        }
        "key"
    } else {
        let row_fp = |row: &[&Value]| -> Vec<CellFingerprint> {
            (0..columns.len())
                .map(|ci| cell_fingerprint(row[ci], sensitive[ci]))
                .collect()
        };

        let mut right_remaining: HashMap<Vec<CellFingerprint>, usize> =
            HashMap::with_capacity(right_rows.len());
        let right_fps: Vec<Vec<CellFingerprint>> = right_rows.iter().map(|r| row_fp(r)).collect();
        for fp in &right_fps {
            *right_remaining.entry(fp.clone()).or_insert(0) += 1;
        }

        let mut matched_quota: HashMap<Vec<CellFingerprint>, usize> = HashMap::new();
        for row in &left_rows {
            let fp = row_fp(row);
            if let Some(cnt) = right_remaining.get_mut(&fp) {
                if *cnt > 0 {
                    *cnt -= 1;
                    *matched_quota.entry(fp).or_insert(0) += 1;
                    matched += 1;
                    continue;
                }
            }
            only_left_count += 1;
            if only_left.len() + only_right.len() < limit {
                only_left.push(build_row_map(&columns, row, &sensitive));
            }
        }

        for (row, fp) in right_rows.iter().zip(right_fps) {
            if let Some(cnt) = matched_quota.get_mut(&fp) {
                if *cnt > 0 {
                    *cnt -= 1;
                    continue;
                }
            }
            only_right_count += 1;
            if only_left.len() + only_right.len() < limit {
                only_right.push(build_row_map(&columns, row, &sensitive));
            }
        }
        "multiset"
    };

    let total_diffs = changed_count + only_left_count + only_right_count;
    let shown_diffs = changed.len() + only_left.len() + only_right.len();
    let report = DiffReport {
        equal: total_diffs == 0 && !incomplete,
        incomplete,
        mode,
        columns,
        key: key_columns,
        left_rows: left.rows.len(),
        right_rows: right.rows.len(),
        matched,
        changed_count,
        only_left_count,
        only_right_count,
        diffs_truncated: shown_diffs < total_diffs,
        changed,
        only_left,
        only_right,
    };

    Ok(DiffOutcome { report, warnings })
}

pub(crate) fn render_text(report: &DiffReport, max_diffs: usize) -> String {
    let mut lines = Vec::new();
    let total_diffs = report.changed_count + report.only_left_count + report.only_right_count;
    if report.equal {
        lines.push(format!(
            "совпадают: {} строк (колонок: {})",
            report.matched,
            report.columns.len()
        ));
        return lines.join("\n");
    }
    if total_diffs == 0 && report.incomplete {
        lines.push(format!(
            "неполное сравнение — выборка усечена, совпадение не подтверждено (совпало {} загруженных строк, колонок: {}); увеличь --max-rows",
            report.matched,
            report.columns.len()
        ));
        return lines.join("\n");
    }

    let incomplete_mark = if report.incomplete {
        " (НЕПОЛНОЕ СРАВНЕНИЕ — выборка усечена)"
    } else {
        ""
    };
    lines.push(format!(
        "есть расхождения{incomplete_mark}: совпало {}, изменено {}, только слева {}, только справа {}",
        report.matched, report.changed_count, report.only_left_count, report.only_right_count
    ));

    if !report.changed.is_empty() {
        lines.push(String::new());
        lines.push(format!("Изменено ({}):", report.changed_count));
        for row in &report.changed {
            lines.push(format!("  ~ {}", format_key_inline(&row.key)));
            for ch in &row.changes {
                let (l_str, r_str) = format_change_pair(&ch.left, &ch.right);
                lines.push(format!("      {}: {l_str} -> {r_str}", ch.column));
            }
        }
    }

    if !report.only_left.is_empty() {
        lines.push(String::new());
        lines.push(format!("Только слева ({}):", report.only_left_count));
        for row in &report.only_left {
            lines.push(format!("  - {}", format_key_inline(row)));
        }
    }

    if !report.only_right.is_empty() {
        lines.push(String::new());
        lines.push(format!("Только справа ({}):", report.only_right_count));
        for row in &report.only_right {
            lines.push(format!("  + {}", format_key_inline(row)));
        }
    }

    if report.diffs_truncated {
        lines.push(String::new());
        lines.push(format!(
            "… показана часть расхождений (лимит --max-diffs {max_diffs}; 0 — без лимита)"
        ));
    }

    lines.join("\n")
}

fn wire_types(wire: sql_kai_lib::broker::WireColumnTypes) -> Vec<Option<Vec<(String, db::Type)>>> {
    wire.into_iter()
        .map(|cols| {
            cols.map(|cols| {
                cols.into_iter()
                    .map(|(name, oid)| (name, db::Type::from_oid(oid).unwrap_or(db::Type::TEXT)))
                    .collect()
            })
        })
        .collect()
}

fn exec_to_table(
    exec: &db::ExecResult,
    types: &[Option<Vec<(String, db::Type)>>],
    label: &str,
) -> Result<(DiffTable, Vec<String>), AppError> {
    let (data, untyped) = output::exec_json(exec, types);
    let mut warnings = Vec::new();
    if untyped > 0 {
        warnings.push(format!(
            "{label}: не удалось определить типы колонок для {untyped} стейтмент(а/ов) — значения строками"
        ));
    }
    let results = data
        .get("results")
        .and_then(Value::as_array)
        .ok_or_else(|| AppError::Usage(format!("{label}: запрос не вернул результатов")))?;
    let target = pick_result_from_slice(results, label)?;
    Ok((parse_result_value(target, label)?, warnings))
}

enum OnlineQuery {
    Done(DiffTable, Vec<String>),
    Failed(ExitCode),
}

fn report_server_messages(
    notices: &[db::Notice],
    dropped: u64,
    left: Option<db::TxLeftover>,
    error: Option<&str>,
) {
    for line in db::server_message_lines(notices, dropped, 0, left, error) {
        eprintln!("{line}");
    }
}

async fn run_online_read_only(
    a: &DiffArgs,
    alias: &str,
    sql: &str,
    side_label: &str,
) -> Result<OnlineQuery, AppError> {
    let max_rows = a.max_rows.clamp(1, MAX_ROWS_CAP);
    if !a.local && !a.no_mux && a.password_env.is_none() && !a.from_sec && a.sec_key.is_none() {
        if let Some(mut b) = broker_client::connect_any().await {
            let profile = match session::resolve_profile(alias) {
                Ok(p) => p,
                Err(e) => {
                    return Ok(OnlineQuery::Failed(envelope::fail(
                        e.code(),
                        &format!("{side_label}: {e}"),
                        &[],
                    )));
                }
            };
            if a.verbose {
                match b.via {
                    broker_client::Via::Gui => eprintln!(
                        "→ {side_label}: через брокер GUI {} ({})",
                        b.hello.server_version, profile.name
                    ),
                    broker_client::Via::Holder => eprintln!(
                        "→ {side_label}: через holder {} ({})",
                        b.hello.server_version, profile.name
                    ),
                }
            }
            let outcome = tokio::select! {
                r = b.query(&profile.id, sql, max_rows, false, true) => r,
                _ = tokio::signal::ctrl_c() => {
                    if let Some(mut c) = broker_client::reconnect(b.via).await {
                        let _ = c.cancel(&profile.id).await;
                    }
                    return Ok(OnlineQuery::Failed(envelope::fail("cancelled", "отменено", &[])));
                }
            };
            match outcome {
                Ok(res) => {
                    report_server_messages(&res.exec.notices, res.exec.notices_dropped, None, None);
                    let types = res.column_types.map(wire_types).unwrap_or_default();
                    let (table, warnings) = exec_to_table(&res.exec, &types, side_label)?;
                    return Ok(OnlineQuery::Done(table, warnings));
                }
                Err(broker_client::BrokerError::Query {
                    message,
                    sqlstate,
                    notices,
                    notices_dropped,
                    tx_rolled_back,
                }) => {
                    report_server_messages(
                        &notices,
                        notices_dropped,
                        tx_rolled_back,
                        Some(&message),
                    );
                    let kind = match sqlstate.as_deref() {
                        Some("25006") => "read_only",
                        Some(_) => "db",
                        None => "refused",
                    };
                    return Ok(OnlineQuery::Failed(envelope::fail(
                        kind,
                        &format!("{side_label}: {message}"),
                        &[],
                    )));
                }
                Err(broker_client::BrokerError::ProdGuard(message)) => {
                    return Ok(OnlineQuery::Failed(envelope::fail(
                        "prod_guard",
                        &format!("{side_label}: {message}"),
                        &[],
                    )));
                }
                // Read-only запрос: обрыв/запертый vault/отказ подключения брокера —
                // безопасный переход на автономную сессию.
                Err(e) => {
                    if a.verbose {
                        eprintln!("… {side_label}: брокер ({e}) — автономный режим");
                    }
                }
            }
        }
    }

    let (_, connected) = match session::open_for(
        alias,
        session::PwSource {
            env: a.password_env.as_deref(),
            from_sec: a.from_sec,
            sec_key: a.sec_key.as_deref(),
        },
        false,
        a.verbose,
        !a.no_mux,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            return Ok(OnlineQuery::Failed(envelope::fail(
                e.code(),
                &format!("{side_label}: {e}"),
                &[],
            )));
        }
    };

    let client = &connected.session.client;
    let exec_res = db::execute_read_only(client, sql, max_rows).await;
    let notices = connected.session.notices.take();
    let exec = match exec_res {
        Ok(exec) => {
            report_server_messages(&notices.notices, notices.dropped, None, None);
            exec
        }
        Err(e) => {
            report_server_messages(&notices.notices, notices.dropped, None, None);
            return Ok(OnlineQuery::Failed(envelope::fail(
                e.code(),
                &format!("{side_label}: {e}"),
                &[],
            )));
        }
    };
    let types = db::statement_column_types(client, sql).await;
    let (table, warnings) = exec_to_table(&exec, &types, side_label)?;
    Ok(OnlineQuery::Done(table, warnings))
}

async fn load_side(
    a: &DiffArgs,
    src: &SideSource,
    side_label: &str,
) -> Result<OnlineQuery, AppError> {
    match src {
        SideSource::Json(path) => Ok(OnlineQuery::Done(load_json_table(path)?, Vec::new())),
        SideSource::Online { alias, sql } => run_online_read_only(a, alias, sql, side_label).await,
    }
}

pub async fn run(a: DiffArgs) -> Result<ExitCode, AppError> {
    let (left_src, right_src) = resolve_sides(&a)?;
    // Запросы выполняются строго последовательно, чтобы не бить по проду параллельно.
    let (left, mut warnings) = match load_side(&a, &left_src, "левая сторона").await? {
        OnlineQuery::Done(t, w) => (t, w),
        OnlineQuery::Failed(code) => return Ok(code),
    };
    let (right, right_warnings) = match load_side(&a, &right_src, "правая сторона").await?
    {
        OnlineQuery::Done(t, w) => (t, w),
        OnlineQuery::Failed(code) => return Ok(code),
    };
    warnings.extend(right_warnings);

    let opts = DiffOptions {
        key_columns: a.key,
        common_columns: a.common_columns,
        max_diffs: a.max_diffs,
        redact: !a.no_redact,
    };
    let outcome = compute_diff(&left, &right, &opts)?;
    warnings.extend(outcome.warnings);

    let exit_u8 = if outcome.report.equal { 0 } else { 1 };
    if a.json {
        let data = serde_json::to_value(&outcome.report).expect("отчёт diff сериализуется");
        envelope::print_result(exit_u8, data, &warnings);
    } else {
        for w in &warnings {
            eprintln!("⚠ sql-kai: {w}");
        }
        println!("{}", render_text(&outcome.report, a.max_diffs));
    }
    Ok(ExitCode::from(exit_u8))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn table(cols: &[&str], rows: Vec<Vec<Value>>, truncated: bool) -> DiffTable {
        DiffTable {
            columns: cols.iter().map(|s| (*s).to_string()).collect(),
            rows,
            truncated,
        }
    }

    #[test]
    fn multiset_ignores_row_order_and_respects_multiplicity() {
        let left = table(
            &["id", "name"],
            vec![vec![json!(1), json!("a")], vec![json!(2), json!("b")]],
            false,
        );
        let right = table(
            &["id", "name"],
            vec![vec![json!(2), json!("b")], vec![json!(1), json!("a")]],
            false,
        );
        let out = compute_diff(&left, &right, &DiffOptions::default()).unwrap();
        assert!(out.report.equal);
        assert_eq!(out.report.mode, "multiset");
        assert_eq!(out.report.matched, 2);
        assert_eq!(out.report.only_left_count, 0);
        assert_eq!(out.report.only_right_count, 0);

        // Дубликат на одной стороне не схлопывается в множество
        let left_dup = table(
            &["id", "name"],
            vec![vec![json!(1), json!("a")], vec![json!(1), json!("a")]],
            false,
        );
        let right_single = table(&["id", "name"], vec![vec![json!(1), json!("a")]], false);
        let out_dup = compute_diff(&left_dup, &right_single, &DiffOptions::default()).unwrap();
        assert!(!out_dup.report.equal);
        assert_eq!(out_dup.report.matched, 1);
        assert_eq!(out_dup.report.only_left_count, 1);
        assert_eq!(out_dup.report.only_right_count, 0);
    }

    #[test]
    fn keyed_diff_reports_changed_only_left_and_only_right_with_limit() {
        let left = table(
            &["id", "status"],
            vec![
                vec![json!(1), json!("ok")],
                vec![json!(2), json!("old")],
                vec![json!(3), json!("gone")],
            ],
            false,
        );
        let right = table(
            &["id", "status"],
            vec![
                vec![json!(1), json!("ok")],
                vec![json!(2), json!("new")],
                vec![json!(4), json!("added")],
            ],
            false,
        );
        let opts = DiffOptions {
            key_columns: vec!["id".into()],
            max_diffs: 2,
            ..Default::default()
        };
        let out = compute_diff(&left, &right, &opts).unwrap();
        assert!(!out.report.equal);
        assert_eq!(out.report.mode, "key");
        assert_eq!(out.report.matched, 1);
        assert_eq!(out.report.changed_count, 1);
        assert_eq!(out.report.only_left_count, 1);
        assert_eq!(out.report.only_right_count, 1);
        assert!(out.report.diffs_truncated);
        assert_eq!(
            out.report.changed.len() + out.report.only_left.len() + out.report.only_right.len(),
            2
        );
        assert_eq!(out.report.changed[0].key["id"], json!(2));
        assert_eq!(out.report.changed[0].changes[0].column, "status");
        assert_eq!(out.report.changed[0].changes[0].left, json!("old"));
        assert_eq!(out.report.changed[0].changes[0].right, json!("new"));
    }

    #[test]
    fn duplicate_key_fails_with_usage() {
        let left = table(
            &["id", "v"],
            vec![vec![json!(7), json!("a")], vec![json!(7), json!("b")]],
            false,
        );
        let right = table(&["id", "v"], vec![vec![json!(7), json!("a")]], false);
        let opts = DiffOptions {
            key_columns: vec!["id".into()],
            ..Default::default()
        };
        let err = compute_diff(&left, &right, &opts).unwrap_err();
        assert_eq!(err.code(), "usage");
        let msg = err.to_string();
        assert!(msg.contains("id=7"), "{msg}");
        assert!(msg.contains("--key"), "{msg}");
    }

    #[test]
    fn mismatched_columns_fail_without_common_columns_and_succeed_with_it() {
        let left = table(
            &["id", "name", "extra_l"],
            vec![vec![json!(1), json!("a"), json!(10)]],
            false,
        );
        let right = table(
            &["name", "id", "extra_r"],
            vec![vec![json!("a"), json!(1), json!(20)]],
            false,
        );
        let err = compute_diff(&left, &right, &DiffOptions::default()).unwrap_err();
        assert_eq!(err.code(), "usage");
        assert!(err.to_string().contains("extra_l"), "{err}");
        assert!(err.to_string().contains("extra_r"), "{err}");

        let opts = DiffOptions {
            common_columns: true,
            ..Default::default()
        };
        let out = compute_diff(&left, &right, &opts).unwrap();
        assert!(out.report.equal);
        assert_eq!(out.report.columns, vec!["id", "name"]);
        assert!(
            out.warnings
                .iter()
                .any(|w| w.contains("extra_l") && w.contains("extra_r")),
            "{:?}",
            out.warnings
        );
    }

    #[test]
    fn truncated_input_marks_report_incomplete_and_not_equal() {
        let left = table(&["id"], vec![vec![json!(1)]], true);
        let right = table(&["id"], vec![vec![json!(1)]], false);
        let out = compute_diff(&left, &right, &DiffOptions::default()).unwrap();
        assert!(!out.report.equal);
        assert!(out.report.incomplete);
        assert!(
            out.warnings.iter().any(|w| w.contains("неполный")),
            "{:?}",
            out.warnings
        );
        let text = render_text(&out.report, 50);
        assert!(text.contains("неполное сравнение"), "{text}");
        assert!(text.contains("--max-rows"), "{text}");
    }

    #[test]
    fn canonical_json_normalizes_numbers_jsonb_keys_and_distinguishes_types() {
        let left = table(
            &["id", "amt", "zero", "big", "meta"],
            vec![vec![
                json!(1),
                serde_json::from_str("1.00").unwrap(),
                serde_json::from_str("-0.0").unwrap(),
                serde_json::from_str("9007199254740993").unwrap(),
                json!({"b": 2, "a": 1}),
            ]],
            false,
        );
        let right = table(
            &["id", "amt", "zero", "big", "meta"],
            vec![vec![
                serde_json::from_str("1e0").unwrap(),
                serde_json::from_str("10e-1").unwrap(),
                json!(0),
                serde_json::from_str("9007199254740993.00").unwrap(),
                json!({"a": 1, "b": 2}),
            ]],
            false,
        );
        let out = compute_diff(&left, &right, &DiffOptions::default()).unwrap();
        assert!(out.report.equal);

        // Большие целые > 2^53 не теряют точность (не округляются через f64)
        let big_a = table(
            &["n"],
            vec![vec![serde_json::from_str("9007199254740993").unwrap()]],
            false,
        );
        let big_b = table(
            &["n"],
            vec![vec![serde_json::from_str("9007199254740992").unwrap()]],
            false,
        );
        assert!(
            !compute_diff(&big_a, &big_b, &DiffOptions::default())
                .unwrap()
                .report
                .equal
        );

        // NULL vs "" и 1 vs "1" различаются и не выглядят одинаково в тексте
        let typed_l = table(
            &["id", "a", "b", "c"],
            vec![vec![json!(1), Value::Null, json!(1), json!(true)]],
            false,
        );
        let typed_r = table(
            &["id", "a", "b", "c"],
            vec![vec![json!(1), json!(""), json!("1"), json!("true")]],
            false,
        );
        let opts = DiffOptions {
            key_columns: vec!["id".into()],
            ..Default::default()
        };
        let typed_out = compute_diff(&typed_l, &typed_r, &opts).unwrap();
        assert!(!typed_out.report.equal);
        let text = render_text(&typed_out.report, 50);
        assert!(text.contains("a: NULL -> \"\""), "{text}");
        assert!(text.contains("b: 1 -> \"1\""), "{text}");
        assert!(text.contains("c: true -> \"true\""), "{text}");
    }

    #[test]
    fn sensitive_column_change_is_detected_without_leaking_canary() {
        let canary_left = "CANARY_SECRET_ALPHA_9981";
        let canary_right = "CANARY_SECRET_BETA_7742";
        let canary_only = "CANARY_SECRET_ONLY_3319";
        let left = table(
            &["id", "password_hash"],
            vec![
                vec![json!(1), json!(canary_left)],
                vec![json!(2), json!("SAME_SECRET_551")],
                vec![json!(3), Value::Null],
                vec![json!(4), json!(canary_only)],
            ],
            false,
        );
        let right = table(
            &["id", "password_hash"],
            vec![
                vec![json!(1), json!(canary_right)],
                vec![json!(2), json!("SAME_SECRET_551")],
                vec![json!(3), json!(canary_right)],
                vec![json!(5), json!(canary_only)],
            ],
            false,
        );
        let opts = DiffOptions {
            key_columns: vec!["id".into()],
            redact: true,
            ..Default::default()
        };
        let out = compute_diff(&left, &right, &opts).unwrap();
        assert!(!out.report.equal);
        assert_eq!(out.report.matched, 1);
        assert_eq!(out.report.changed_count, 2);
        assert_eq!(out.report.only_left_count, 1);
        assert_eq!(out.report.only_right_count, 1);
        assert_eq!(
            out.report.changed[0].changes[0].right,
            json!(REDACTED_CHANGED)
        );
        assert_eq!(out.report.changed[1].changes[0].left, Value::Null);
        assert_eq!(
            out.report.changed[1].changes[0].right,
            json!(redact::REDACTED)
        );
        assert_eq!(
            out.report.only_left[0]["password_hash"],
            json!(redact::REDACTED)
        );
        assert_eq!(
            out.report.only_right[0]["password_hash"],
            json!(redact::REDACTED)
        );
        assert!(
            out.warnings.iter().any(|w| w.contains("password_hash")),
            "{:?}",
            out.warnings
        );

        let text = render_text(&out.report, 50);
        let json_str = serde_json::to_string(&out.report).unwrap();
        for leaked in [canary_left, canary_right, canary_only, "SAME_SECRET_551"] {
            assert!(!text.contains(leaked), "утечка в тексте: {text}");
            assert!(!json_str.contains(leaked), "утечка в JSON: {json_str}");
        }

        // Чувствительный --key с дубликатом не утекает даже в текст ошибки
        let dup_secret = "CANARY_DUP_TOKEN_8821";
        let dup_tbl = table(
            &["api_token", "v"],
            vec![
                vec![json!(dup_secret), json!(1)],
                vec![json!(dup_secret), json!(2)],
            ],
            false,
        );
        let dup_err = compute_diff(
            &dup_tbl,
            &dup_tbl,
            &DiffOptions {
                key_columns: vec!["api_token".into()],
                redact: true,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(dup_err.code(), "usage");
        assert!(!dup_err.to_string().contains(dup_secret), "{dup_err}");
        assert!(dup_err.to_string().contains(redact::REDACTED), "{dup_err}");
    }

    #[test]
    fn offline_json_parses_envelope_and_raw_and_rejects_invalid_shapes() {
        let dir = std::env::temp_dir().join(format!("sql-kai-diff-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let env_file = dir.join("left.json");
        let raw_file = dir.join("right.json");
        let err_file = dir.join("err.json");

        std::fs::write(
            &env_file,
            serde_json::to_string(&json!({
                "v": 1,
                "command": "q",
                "exit": 0,
                "data": {
                    "results": [
                        {"columns": [], "rows": [], "rowsAffected": null, "truncated": false},
                        {"columns": ["id", "name"], "rows": [[1, "alice"]], "rowsAffected": null, "truncated": false}
                    ],
                    "durationMs": 5
                },
                "error": null
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            &raw_file,
            serde_json::to_string(&json!({
                "columns": ["id", "name"],
                "rows": [[1, "alice"]],
                "truncated": false
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            &err_file,
            serde_json::to_string(&json!({
                "v": 1,
                "command": "q",
                "exit": 1,
                "data": null,
                "error": {"kind": "db", "message": "relation does not exist"}
            }))
            .unwrap(),
        )
        .unwrap();

        let left = load_json_table(&env_file).unwrap();
        let right = load_json_table(&raw_file).unwrap();
        let out = compute_diff(&left, &right, &DiffOptions::default()).unwrap();
        assert!(out.report.equal);

        let err = load_json_table(&err_file).unwrap_err();
        assert_eq!(err.code(), "usage");
        assert!(err.to_string().contains("relation does not exist"), "{err}");

        // Пустой results, два SELECT в одном батче и не-объект отвергаются как usage
        let empty_res = parse_json_table(
            &json!({"v": 1, "data": {"results": []}, "error": null}).to_string(),
            "empty.json",
        )
        .unwrap_err();
        assert_eq!(empty_res.code(), "usage");

        let multi_res = parse_json_table(
            &json!({
                "v": 1,
                "data": {
                    "results": [
                        {"columns": ["a"], "rows": [[1]], "truncated": false},
                        {"columns": ["b"], "rows": [[2]], "truncated": false}
                    ]
                },
                "error": null
            })
            .to_string(),
            "multi.json",
        )
        .unwrap_err();
        assert_eq!(multi_res.code(), "usage");
        assert!(multi_res.to_string().contains("2"), "{multi_res}");

        let non_obj = parse_json_table("[1, 2]", "arr.json").unwrap_err();
        assert_eq!(non_obj.code(), "usage");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn max_rows_parser_enforces_broker_bounds() {
        assert_eq!(parse_max_rows("1").unwrap(), 1);
        assert_eq!(parse_max_rows("100000").unwrap(), 100_000);
        assert!(parse_max_rows("0").is_err());
        assert!(parse_max_rows("100001").is_err());
    }
}
