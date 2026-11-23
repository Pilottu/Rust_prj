#![allow(dead_code)]

// Запись принятой команды в dbo.CommandResults. По CmdKey находим привязку
// (dbo.CommandBindings: Role, ResultKey), по ResultKey — строку результата
// и её ValueMode (bit / set / delta / text). OPC-сервер опрашивает эту таблицу.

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
    /// Приращение для пар «+/-», если число в команде не прозвучало.
    pub default_step: f32,
}

impl Default for OpcConfig {
    fn default() -> Self {
        Self { enabled: true, bit_reset_s: 2.0, default_step: 1.0 }
    }
}

pub struct Written {
    /// "bit", "set", "delta" или "text".
    pub mode: String,
    pub bit_on: bool,
    /// Одиночный бит: после записи единицы его надо сбросить («пинок»).
    pub pulse: bool,
    pub value: Option<f64>,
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

fn read_opt_i64(row: &mut odbc_api::CursorRow<'_>, column: u16) -> Result<Option<i64>, Box<dyn Error>> {
    let mut value = Nullable::<i64>::null();
    row.get_data(column, &mut value)?;
    Ok(value.into_opt())
}

/// Записывает результат команды. `Ok(None)` — привязки нет, команда не «в работе» или нет строки результата.
pub fn write_result(
    sql: &SqlConfig,
    cmd_key: &str,
    number: Option<u32>,
    phrase: &str,
    default_step: f32,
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
    if let Some(mut cursor) = connection.execute(
        "SELECT CAST(Active AS INT), [Role], ResultKey FROM dbo.CommandBindings WHERE CmdKey = ?",
        (&key,),
        None,
    )? {
        if let Some(mut row) = cursor.next_row()? {
            active = read_opt_i32(&mut row, 1)?.unwrap_or(1) != 0;
            role = read_string(&mut row, 2)?.trim().to_lowercase();
            result_key = read_string(&mut row, 3)?;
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
            let step = number.map(f64::from).unwrap_or(default_step as f64);
            let v = if role == "neg" { -step } else { step };
            connection.execute(
                "UPDATE dbo.CommandResults SET ValueNum = ?, Seq = Seq + 1, UpdatedAt = SYSUTCDATETIME() WHERE CmdKey = ?",
                (&v, &rkey),
                None,
            )?;
            value = Some(v);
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
    Ok(Some(Written { mode, bit_on, pulse, value, seq, result_key: result_key.clone() }))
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
        assert_eq!(c.default_step, 1.0);
    }

    #[test]
    fn sql_text_escapes_quotes() {
        assert_eq!(sql_text("it's"), "N'it''s'");
    }
}