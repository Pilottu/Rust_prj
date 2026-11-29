#![allow(dead_code)]

// Запись принятой команды в dbo.CommandResults. По CmdKey находим привязку
// (dbo.CommandBindings: Role, ResultKey, Step), по ResultKey — строку результата
// и её ValueMode (bit / set / delta / text). OPC-сервер опрашивает эту таблицу.

use std::collections::HashSet;
use std::error::Error;
use std::time::Duration;

use odbc_api::{ConnectionOptions, Cursor, Environment, IntoParameter, Nullable};
use serde::Deserialize;

use crate::sql_pool::SqlConfig;

/// Секция [opc] файла config.toml.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct OpcConfig {
    /// Писать принятые команды в dbo.CommandResults.
    pub enabled: bool,
    /// Для одиночной битовой команды («пинок»): через сколько секунд вернуть 1 в 0. 0 — не сбрасывать.
    /// У пар «вкл/выкл» бит хранит состояние и не сбрасывается.
    pub bit_reset_s: f32,
    /// Запасной шаг для пар «+/-», если в dbo.CommandBindings.Step пусто или не больше нуля.
    pub default_step: f32,
}

impl Default for OpcConfig {
    fn default() -> Self {
        Self { enabled: true, bit_reset_s: 2.0, default_step: 5.0 }
    }
}

/// Что приращение сделало с уставкой, с которой оно связано.
pub struct TargetUpdate {
    pub result_key: String,
    /// Значение уставки до приращения (None — в SQL ещё пусто, считаем от нуля).
    pub before: Option<f64>,
    pub after: f64,
    /// Результат упёрся в границы слота (например, 0–100).
    pub clamped: bool,
    pub seq: i64,
}

pub struct Written {
    /// "bit", "set", "delta" или "text".
    pub mode: String,
    pub bit_on: bool,
    /// Одиночный бит: после записи единицы его надо сбросить («пинок»).
    pub pulse: bool,
    pub value: Option<f64>,
    /// Для приращения: шаг взят из настройки по умолчанию (число голосом не прозвучало).
    pub default_used: bool,
    /// Для приращения: связь с уставкой задана (LinkKey не пуст).
    pub linked: bool,
    /// Для приращения: новое значение уставки.
    pub target: Option<TargetUpdate>,
    pub seq: i64,
    pub result_key: String,
}

/// Строка для вставки в SQL как N'...' (кавычки удваиваются).
fn sql_text(value: &str) -> String {
    let short: String = value.chars().take(256).collect();
    format!("N'{}'", short.replace('\'', "''"))
}

fn read_string(row: &mut odbc_api::CursorRow<'_>, column: u16) -> Result<String, Box<dyn Error>> {
    let mut value = Vec::new();
    row.get_wide_text(column, &mut value)?;
    Ok(String::from_utf16_lossy(&value))
}

fn read_opt_i32(row: &mut odbc_api::CursorRow<'_>, column: u16) -> Result<Option<i32>, Box<dyn Error>> {
    let mut value = Nullable::<i32>::null();
    row.get_data(column, &mut value)?;
    Ok(value.into_opt())
}

fn read_opt_f64(row: &mut odbc_api::CursorRow<'_>, column: u16) -> Result<Option<f64>, Box<dyn Error>> {
    let mut value = Nullable::<f64>::null();
    row.get_data(column, &mut value)?;
    Ok(value.into_opt())
}

fn read_opt_i64(row: &mut odbc_api::CursorRow<'_>, column: u16) -> Result<Option<i64>, Box<dyn Error>> {
    let mut value = Nullable::<i64>::null();
    row.get_data(column, &mut value)?;
    Ok(value.into_opt())
}

/// Команды приращения («Увеличить» / «Уменьшить»): пары «+ / -» с числовым значением.
/// Только для них число, названное голосом без слота в CAD («на десять»), считается шагом.
pub fn load_delta_keys(sql: &SqlConfig) -> Result<HashSet<String>, Box<dyn Error>> {
    let environment = Environment::new()?;
    let connection =
        environment.connect_with_connection_string(&sql.connection_string(), ConnectionOptions::default())?;
    let mut keys = HashSet::new();
    if let Some(mut cursor) = connection.execute(
        "SELECT CmdKey FROM dbo.CommandBindings WHERE Active = 1 AND [Role] IN (N'pos', N'neg') AND ValueType = N'num'",
        (),
        None,
    )? {
        while let Some(mut row) = cursor.next_row()? {
            keys.insert(read_string(&mut row, 1)?);
        }
    }
    Ok(keys)
}

/// Записывает результат команды. `Ok(None)` — привязки нет, команда не «в работе» или нет строки результата.
pub fn write_result(
    sql: &SqlConfig,
    cmd_key: &str,
    number: Option<u32>,
    phrase: &str,
    default_step: f32,
    // Границы слота уставки (мин, макс) по её CmdKey, например (0, 100).
    slot_of: &dyn Fn(&str) -> Option<(f64, f64)>,
) -> Result<Option<Written>, Box<dyn Error>> {
    let environment = Environment::new()?;
    let connection =
        environment.connect_with_connection_string(&sql.connection_string(), ConnectionOptions::default())?;
    // CmdKey — только цифры и дефисы, поэтому обычная строка безопасна.
    let key = cmd_key.into_parameter();

    let mut found = false;
    let mut active = false;
    let mut role = String::new();
    let mut result_key = String::new();
    let mut bound_step = 0.0f64;
    let mut link_key = String::new();
    if let Some(mut cursor) = connection.execute(
        "SELECT CAST(Active AS INT), [Role], ResultKey, CONVERT(NVARCHAR(32), Step), ISNULL(LinkKey, N'') \
         FROM dbo.CommandBindings WHERE CmdKey = ?",
        (&key,),
        None,
    )? {
        if let Some(mut row) = cursor.next_row()? {
            active = read_opt_i32(&mut row, 1)?.unwrap_or(1) != 0;
            role = read_string(&mut row, 2)?.trim().to_lowercase();
            result_key = read_string(&mut row, 3)?;
            bound_step = read_string(&mut row, 4)?
                .trim()
                .replace(',', ".")
                .parse::<f64>()
                .unwrap_or(0.0);
            link_key = read_string(&mut row, 5)?;
            found = true;
        }
    }
    if !found || !active {
        return Ok(None);
    }
    if result_key.trim().is_empty() {
        result_key = cmd_key.to_string();
    }
    let rkey = result_key.as_str().into_parameter();

    let mut mode = String::new();
    let mut has_row = false;
    if let Some(mut cursor) = connection.execute(
        "SELECT ValueMode FROM dbo.CommandResults WHERE CmdKey = ?",
        (&rkey,),
        None,
    )? {
        if let Some(mut row) = cursor.next_row()? {
            mode = read_string(&mut row, 1)?.trim().to_lowercase();
            has_row = true;
        }
    }
    if !has_row {
        return Ok(None);
    }

    let mut bit_on = false;
    let mut pulse = false;
    let mut default_used = false;
    let mut target: Option<TargetUpdate> = None;
    let mut value: Option<f64> = None;
    let mode = match mode.as_str() {
        "set" | "delta" | "text" => mode,
        _ => "bit".to_string(),
    };
    match mode.as_str() {
        "set" => {
            let n = number.ok_or("у команды-уставки число не услышано")?;
            let v = n as f64;
            connection.execute(
                "UPDATE dbo.CommandResults SET ValueNum = ?, Seq = Seq + 1, UpdatedAt = SYSUTCDATETIME() WHERE CmdKey = ?",
                (&v, &rkey),
                None,
            )?;
            value = Some(v);
        }
        "delta" => {
            // Число названо голосом — берём его, иначе шаг по умолчанию из dbo.CommandBindings.Step.
            let fallback = if bound_step > 0.0 { bound_step } else { default_step as f64 };
            let step = match number {
                Some(n) => n as f64,
                None => {
                    default_used = true;
                    fallback
                }
            };
            let v = if role == "neg" { -step } else { step };
            connection.execute(
                "UPDATE dbo.CommandResults SET ValueNum = ?, Seq = Seq + 1, UpdatedAt = SYSUTCDATETIME() WHERE CmdKey = ?",
                (&v, &rkey),
                None,
            )?;
            value = Some(v);

            // Приращение связано с уставкой: новая уставка = прежняя + приращение, в границах слота.
            if !link_key.trim().is_empty() {
                let tkey = link_key.as_str().into_parameter();
                let mut before: Option<f64> = None;
                let mut target_found = false;
                if let Some(mut cursor) = connection.execute(
                    "SELECT ValueNum FROM dbo.CommandResults WHERE CmdKey = ?",
                    (&tkey,),
                    None,
                )? {
                    if let Some(mut row) = cursor.next_row()? {
                        before = read_opt_f64(&mut row, 1)?;
                        target_found = true;
                    }
                }
                if target_found {
                    let mut after = before.unwrap_or(0.0) + v;
                    let mut clamped = false;
                    if let Some((lo, hi)) = slot_of(&link_key) {
                        if lo <= hi {
                            let limited = after.clamp(lo, hi);
                            clamped = limited != after;
                            after = limited;
                        }
                    }
                    after = (after * 1000.0).round() / 1000.0;
                    connection.execute(
                        "UPDATE dbo.CommandResults SET ValueNum = ?, Seq = Seq + 1, UpdatedAt = SYSUTCDATETIME() WHERE CmdKey = ?",
                        (&after, &tkey),
                        None,
                    )?;
                    let mut target_seq = 0;
                    if let Some(mut cursor) = connection.execute(
                        "SELECT CAST(Seq AS BIGINT) FROM dbo.CommandResults WHERE CmdKey = ?",
                        (&tkey,),
                        None,
                    )? {
                        if let Some(mut row) = cursor.next_row()? {
                            target_seq = read_opt_i64(&mut row, 1)?.unwrap_or(0);
                        }
                    }
                    target = Some(TargetUpdate {
                        result_key: link_key.clone(),
                        before,
                        after,
                        clamped,
                        seq: target_seq,
                    });
                }
            }
        }
        "text" => {
            // Задел под будущие скрипты для ПК: пока пишем число или фразу команды.
            let text = sql_text(&number.map(|n| n.to_string()).unwrap_or_else(|| phrase.to_string()));
            connection.execute(
                &format!(
                    "UPDATE dbo.CommandResults SET ValueText = {text}, Seq = Seq + 1, UpdatedAt = SYSUTCDATETIME() WHERE CmdKey = ?"
                ),
                (&rkey,),
                None,
            )?;
        }
        _ => {
            bit_on = role != "neg";
            pulse = role != "pos" && role != "neg";
            connection.execute(
                &format!(
                    "UPDATE dbo.CommandResults SET ValueBit = {}, Seq = Seq + 1, UpdatedAt = SYSUTCDATETIME() WHERE CmdKey = ?",
                    u8::from(bit_on)
                ),
                (&rkey,),
                None,
            )?;
        }
    }

    let mut seq = 0;
    if let Some(mut cursor) = connection.execute(
        "SELECT CAST(Seq AS BIGINT) FROM dbo.CommandResults WHERE CmdKey = ?",
        (&rkey,),
        None,
    )? {
        if let Some(mut row) = cursor.next_row()? {
            seq = read_opt_i64(&mut row, 1)?.unwrap_or(0);
        }
    }
    let linked = !link_key.trim().is_empty();
    Ok(Some(Written { mode, bit_on, pulse, value, default_used, linked, target, seq, result_key: result_key.clone() }))
}

/// Через `delay` возвращает бит в 0, если за это время не пришла новая команда (Seq тот же).
pub fn schedule_bit_reset(sql: SqlConfig, result_key: String, seq: i64, delay: Duration) {
    std::thread::spawn(move || {
        std::thread::sleep(delay);
        let result = (|| -> Result<(), Box<dyn Error>> {
            let environment = Environment::new()?;
            let connection = environment
                .connect_with_connection_string(&sql.connection_string(), ConnectionOptions::default())?;
            let key = result_key.as_str().into_parameter();
            connection.execute(
                "UPDATE dbo.CommandResults SET ValueBit = 0, UpdatedAt = SYSUTCDATETIME() WHERE CmdKey = ? AND Seq = ?",
                (&key, &seq),
                None,
            )?;
            Ok(())
        })();
        if let Err(error) = result {
            eprintln!("OPC: не удалось сбросить бит {result_key}: {error}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults() {
        let c = OpcConfig::default();
        assert!(c.enabled);
        assert_eq!(c.bit_reset_s, 2.0);
        assert_eq!(c.default_step, 5.0);
    }

    #[test]
    fn sql_text_escapes_quotes() {
        assert_eq!(sql_text("it's"), "N'it''s'");
    }
}