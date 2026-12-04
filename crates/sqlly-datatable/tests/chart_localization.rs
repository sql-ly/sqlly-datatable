//! Chart category labels under an installed translator. Its own test
//! binary: the translator is process-wide.
#![allow(clippy::expect_used)]

use sqlly_datatable::chart::model::ChartData;
use sqlly_datatable::localization::{clear_translator, install_translator};
use sqlly_datatable::{CellValue, ChartConfig, Column, ColumnKind};

#[test]
fn null_and_boolean_categories_are_localized() {
    let columns = vec![
        Column::new("flag", ColumnKind::Boolean, 80.0),
        Column::new("n", ColumnKind::Integer, 80.0),
    ];
    let rows = vec![
        vec![CellValue::None, CellValue::Integer(1)],
        vec![CellValue::Boolean(true), CellValue::Integer(2)],
    ];
    let config = ChartConfig {
        label_column: Some(0),
        ..ChartConfig::default()
    };

    // Without a translation, NULL reads as the grid's NULL placeholder.
    let data = ChartData::extract_with_config(&columns, &rows, &config).expect("chartable");
    assert_eq!(data.categories, vec!["NULL", "true"]);

    install_translator(|key: &str, _: &[(&str, &str)]| match key {
        "datatable.chart.category.null" => Some("NULO".to_string()),
        "datatable.chart.category.true" => Some("verdadero".to_string()),
        _ => None,
    });
    let data = ChartData::extract_with_config(&columns, &rows, &config).expect("chartable");
    clear_translator();
    assert_eq!(data.categories, vec!["NULO", "verdadero"]);
}
