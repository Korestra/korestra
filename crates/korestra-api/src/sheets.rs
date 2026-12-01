// SPDX-License-Identifier: Apache-2.0
//! Spreadsheet cells.
//! One named sheet, headers and rows. A row or a query returns only that,
//! so a question can be answered from one cell.

use korestra_attachments::SheetGrid;
use serde_json::{json, Value};

/// What `drive_read_file` returns for a spreadsheet. Other sheets' cells
/// are not included.
pub fn slice(
    grids: &[SheetGrid],
    sheet: &str,
    row: Option<usize>,
    query: &str,
) -> Result<Value, String> {
    if grids.is_empty() {
        return Err("the file has no sheets".into());
    }
    let names: Vec<&str> = grids.iter().map(|g| g.name.as_str()).collect();
    let grid = if sheet.trim().is_empty() {
        &grids[0]
    } else {
        grids
            .iter()
            .find(|g| g.name.eq_ignore_ascii_case(sheet.trim()))
            .ok_or_else(|| format!("no sheet {sheet:?}; sheets: {}", names.join(", ")))?
    };
    let (headers, data): (Vec<String>, Vec<(usize, Vec<String>)>) = if grid.rows.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        let headers = grid.rows[0].clone();
        let data = grid
            .rows
            .iter()
            .enumerate()
            .skip(1)
            .map(|(i, cells)| (i + 1, cells.clone()))
            .collect();
        (headers, data)
    };
    let wanted: Vec<String> = query
        .split_whitespace()
        .map(|w| w.to_lowercase())
        .filter(|w| !w.is_empty())
        .collect();
    let mut chosen: Vec<(usize, Vec<String>)> = if let Some(row) = row {
        data.into_iter().filter(|(n, _)| *n == row).collect()
    } else if !wanted.is_empty() {
        data.into_iter()
            .filter(|(_, cells)| {
                let hay = cells.join(" ").to_lowercase();
                wanted.iter().all(|w| hay.contains(w))
            })
            .take(5)
            .collect()
    } else {
        data.into_iter().take(15).collect()
    };
    if let Some(row) = row {
        if chosen.is_empty() {
            return Err(format!("sheet {} has no row {row}", grid.name));
        }
    }
    let rows: Vec<Value> = chosen
        .drain(..)
        .map(|(n, cells)| {
            let mut map = serde_json::Map::new();
            for (i, header) in headers.iter().enumerate() {
                let key = if header.trim().is_empty() {
                    format!("column {}", i + 1)
                } else {
                    header.clone()
                };
                map.insert(key, json!(cells.get(i).cloned().unwrap_or_default()));
            }
            json!({"row": n, "cells": map})
        })
        .collect();
    let citation = match rows.as_slice() {
        [one] => format!("Sheet {}, row {}", grid.name, one["row"]),
        [first, ..] => format!(
            "Sheet {}, rows {}–{}",
            grid.name,
            first["row"],
            rows.last().unwrap()["row"]
        ),
        [] => format!("Sheet {}, no matching rows", grid.name),
    };
    Ok(json!({
        "sheet": grid.name,
        "sheets": names,
        "headers": headers,
        "rows": rows,
        "citation": citation,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plants() -> Vec<SheetGrid> {
        vec![
            SheetGrid {
                name: "Plants".into(),
                rows: vec![
                    vec!["Plant".into(), "Capacity".into()],
                    vec!["Dahej".into(), "1200".into()],
                    vec!["Surat".into(), "9900".into()],
                ],
            },
            SheetGrid {
                name: "Costs".into(),
                rows: vec![
                    vec!["Plant".into(), "Cost".into()],
                    vec!["Dahej".into(), "40".into()],
                ],
            },
        ]
    }

    #[test]
    fn a_query_returns_one_row_and_not_the_rest_of_the_workbook() {
        let case: Value =
            serde_json::from_str(include_str!("../tests/fixtures/spreadsheet-cells.json")).unwrap();
        let case = &case[0];
        let out = slice(&plants(), "Plants", None, "Dahej").unwrap();
        assert_eq!(out["citation"], case["expected_citation"]);
        let text = out.to_string();
        assert!(text.contains("1200"), "{text}");
        for absent in case["absent"].as_array().unwrap() {
            let word = absent.as_str().unwrap();
            assert!(!text.contains(word), "{word} leaked into {text}");
        }
        assert!(!text.contains("\"Cost\""), "{text}");
    }
}
