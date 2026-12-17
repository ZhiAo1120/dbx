use super::*;
use serde_json::json;

fn column(name: &str, kind: &str, default: Option<&str>) -> db::ColumnInfo {
    db::ColumnInfo {
        name: name.into(),
        data_type: kind.into(),
        is_nullable: true,
        column_default: default.map(str::to_owned),
        ..Default::default()
    }
}

#[test]
fn bounded_numbers_and_exact_page_values() {
    assert_eq!(map_column_type("NUMBER", &DatabaseType::Oracle, &DatabaseType::Mysql), "DECIMAL(65,30)");
    assert_eq!(mapped_type("number(38, 12)").unwrap().unwrap(), "DECIMAL(38,12)");
    for kind in ["NUMBER(10,-2)", "NUMBER(3,5)", "NUMBER(*,2)", "NUMBER(38,31)", "NUMBER(39)", "NUMBER(0)"] {
        assert!(validate_schema(&[column("n", kind, None)]).is_err(), "{kind}");
    }
    let plan = |ty| projection(&[column("n", "NUMBER", None)], &["n".into()], &[column("n", ty, None)]).unwrap();
    let wide = plan("decimal(65,30)");
    assert!(wide.sql.contains("'TM9'"));
    for value in [
        "12345678901",
        "123456789012345",
        "-123456789012345.12345",
        "12345678901234567890123456789012345.123456789012345678901234567890",
    ] {
        let mut row = vec![vec![json!(value)]];
        wide.normalize(&mut row, 0).unwrap();
        assert_eq!(row[0][0].to_string(), value.trim_end_matches('0'));
    }
    for value in [json!("1E35"), json!("1E-31"), json!("0.0000000000000000000000000000001"), json!(1.1)] {
        assert!(wide.normalize(&mut [vec![value]], 0).is_err());
    }
    let narrow = plan("decimal(10,2)");
    assert!(narrow.normalize(&mut [vec![json!("1.001")]], 0).is_err());
    assert!(plan("decimal(10,0)").normalize(&mut [vec![json!("12345678901")]], 0).is_err());
    let mut row = vec![vec![json!("1200E-4")], vec![Value::Null]];
    narrow.normalize(&mut row, 0).unwrap();
    assert_eq!(row[0][0].to_string(), "0.12");
}

#[test]
fn temporal_defaults_and_incompatible_definitions() {
    for n in 0..=6 {
        assert_eq!(mapped_type(&format!("TIMESTAMP({n})")).unwrap(), Some(format!("DATETIME({n})")));
    }
    for (kind, default) in [
        ("TIMESTAMP(7)", None),
        ("TIMESTAMP(6) WITH TIME ZONE", None),
        ("DATE", Some("SYSDATE+1")),
        ("VARCHAR2(8)", Some("SYSDATE")),
        ("DATE", Some("'SYSDATE'")),
        ("NUMBER(4,2)", Some("1.234")),
    ] {
        assert!(validate_schema(&[column("c", kind, default)]).is_err());
    }
    let mut c = column("d", "DATE", Some("''"));
    c.is_nullable = false;
    assert!(validate_schema(&[c]).unwrap_err().contains("NOT NULL"));
    let date = projection(&[column("d", "DATE", None)], &["d".into()], &[column("d", "datetime", None)]).unwrap();
    for v in ["0000-01-01 12:00:00 AD", "2000-01-01 12:00:00 BC"] {
        assert!(date.normalize(&mut [vec![json!(v)]], 0).is_err());
    }
}

fn validate_schema(columns: &[db::ColumnInfo]) -> Result<u64, String> {
    validate_schema_with_defaults(columns, &HashMap::new())
}

#[test]
fn number_target_uses_actual_integer_ranges() {
    for (kind, last, beyond) in [
        ("TINYINT", "-128", "-129"),
        ("INT(11) UNSIGNED", "4294967295", "4294967296"),
        ("BIGINT", "9223372036854775807", "9223372036854775808"),
        ("BIGINT UNSIGNED", "18446744073709551615", "18446744073709551616"),
    ] {
        let domain = NumberTarget::parse(kind).unwrap();
        assert_eq!(domain.literal(last).as_deref(), Some(last));
        assert!(domain.literal(beyond).is_none());
        assert!(domain.literal("0.1").is_none());
    }
    let unsigned = NumberTarget::parse("DECIMAL(5,2) UNSIGNED").unwrap();
    assert!(unsigned.literal("-0.01").is_none());
    assert_eq!(unsigned.literal("1.20").as_deref(), Some("1.2"));
}

#[test]
fn character_dates_follow_source_format() {
    let (sql, n) = date_default("YYYY/MM/DD HH24:MI:SS", &[]).unwrap();
    assert_eq!(n, 19);
    assert!(sql.contains("%Y/%m/%d %H:%i:%s"));
    let (sql, n) = date_default("DD-MON-YY", &["Mon"; 12]).unwrap();
    assert!(sql.contains("ELT(MONTH(CURRENT_DATE),"));
    assert_eq!(n, 9);
    assert!(date_default("DD-MON-YY", &[]).is_err());
    assert!(date_default("YYYY;SELECT", &[]).is_err());
}

#[test]
fn early_dates_and_character_defaults() {
    let date = projection(&[column("d", "DATE", None)], &["d".into()], &[column("d", "datetime", None)]).unwrap();
    let mut rows = vec![vec![json!("0001-01-01 12:34:56 AD")]];
    date.normalize(&mut rows, 0).unwrap();
    assert_eq!(rows[0][0], "0001-01-01 12:34:56");
    assert_eq!(default_clause(&column("v", "VARCHAR2(1)", Some("0")), "VARCHAR(1)").unwrap().unwrap(), "DEFAULT '0'");
    assert!(default_clause(&column("v", "VARCHAR2(31)", Some("sys_guid()")), "VARCHAR(31)").is_err());
}

#[test]
fn blob_projection_checks_the_target_capacity() {
    let cols = [column("b", "BLOB", None)];
    let targets = [column("b", "LONGBLOB", None)];
    let names = ["b".to_string()];
    let plan = projection(&cols, &names, &targets).unwrap();
    let mut row = vec![vec![json!(format!("0x{}", "ab".repeat(65536)))]];
    let mut narrow = targets.clone();
    narrow[0].data_type = "blob".into();
    assert!(projection(&cols, &names, &narrow).unwrap().normalize(&mut row.clone(), 0).is_err());
    plan.normalize(&mut row, 0).unwrap();
    assert_eq!(map_column_type("BLOB", &DatabaseType::Oracle, &DatabaseType::Mysql), "LONGBLOB");
}
fn check(expr: &str) -> db::ConstraintInfo {
    serde_json::from_value(
        json!({"name":"CK_CODE","constraint_type":"CHECK","definition":expr,"enabled":true,"valid":true}),
    )
    .unwrap()
}

#[test]
fn oracle_checks_resolve_columns_without_copying_sql() {
    let mut cols = [column("code", "VARCHAR2(5)", None)];
    cols[0].is_nullable = false;
    let lower = TransferColumnNameCase::Lower;
    assert_eq!(check_definition(&check(r#""CODE" IS NOT NULL"#), &cols, lower).unwrap(), None);
    assert_eq!(
        check_definition(&check("CODE IN ('01','02')"), &cols, lower).unwrap().unwrap(),
        "CONSTRAINT `CK_CODE` CHECK (`code` IN ('01', '02')) ENFORCED"
    );
    for expr in [
        "MISSING IN ('01')",
        "CODE IN (sysdate)",
        "CODE IN ('')",
        "CODE IN ('01'); SELECT 1",
        "CODE IN (SELECT value FROM other)",
    ] {
        assert!(check_definition(&check(expr), &cols, lower).is_err(), "{expr}");
    }
    let numeric = [column("amount", "NUMBER(12,2)", None)];
    let predicate =
        check_definition(&check("amount IS NULL OR amount BETWEEN -10.5 AND 20"), &numeric, lower).unwrap().unwrap();
    assert!(predicate.contains("`amount` IS NULL OR `amount` BETWEEN -10.5 AND 20"));
    let mut disabled = check("CODE IN ('01')");
    disabled.enabled = Some(false);
    assert_eq!(check_definition(&disabled, &cols, lower).unwrap(), None);
}

fn wide(count: usize, kind: &str) -> Vec<db::ColumnInfo> {
    (0..count).map(|i| column(&format!("C{i}"), kind, None)).collect()
}

#[test]
fn width_checks_use_mapped_types() {
    assert!(check_width(validate_schema(&wide(17, "VARCHAR2(4000 CHAR)")).unwrap(), 1).unwrap_err().contains("65535"));
    assert!(validate_schema(&wide(40, "NVARCHAR2(2000)")).is_ok());
    assert!(validate_schema(&wide(2, "VARCHAR2(4000 BYTE)")).is_ok());
}

#[test]
fn widen_only_unprotected_long_varchars() {
    let mut ordinary = wide(100, "VARCHAR2(160)");
    fit_varchars(&mut ordinary, 16000, 4, &HashSet::new()).unwrap();
    assert!(ordinary.iter().all(|c| c.data_type == "VARCHAR2(160)"));
    let mut short = wide(100, "VARCHAR2(200)");
    fit_varchars(&mut short, 20000, 4, &HashSet::new()).unwrap();
    assert!(short.iter().any(|c| c.data_type == "TEXT"));
    let mut cols = wide(5, "VARCHAR2(4000 BYTE)");
    cols[0].is_primary_key = true;
    cols[1].is_unique = true;
    cols[2].column_default = Some("'fixed'".into());
    let protected = HashSet::from(["C3".to_owned()]);
    let chars = validate_schema(&cols).unwrap();
    fit_varchars(&mut cols, chars, 4, &protected).unwrap();
    assert!(cols[..4].iter().all(|c| c.data_type == "VARCHAR2(4000 BYTE)"));
    assert_eq!(cols[4].data_type, "TEXT");
    cols[4].data_type = "VARCHAR2(4000)".into();
    cols[4].is_unique = true;
    assert!(fit_varchars(&mut cols, chars, 4, &protected).is_err());
}

// Only session-local temporary tables in a disposable utf8mb4 MySQL 8 database.
#[tokio::test]
#[ignore = "requires DBX_LIVE_ORACLE_MYSQL_URL"]
async fn mysql_round_trip() {
    use mysql_async::prelude::Queryable;
    let url = std::env::var("DBX_LIVE_ORACLE_MYSQL_URL").unwrap();
    let mut conn = mysql_async::Conn::new(mysql_async::Opts::from_url(&url).unwrap()).await.unwrap();
    let ddl =
        |cols: &[db::ColumnInfo], name: &str| {
            validate_schema(cols).unwrap();
            generate_create_table_ddl(cols, name, "", "", &DatabaseType::Mysql, &DatabaseType::Oracle, None, None)
                .replacen("CREATE TABLE IF NOT EXISTS", "CREATE TEMPORARY TABLE", 1)
        };
    let numbers = [column("N", "NUMBER", None)];
    conn.query_drop(ddl(&numbers, "dbx_numbers")).await.unwrap();
    let names = vec!["N".to_string()];
    let types = vec![Some("NUMBER".to_string())];
    let target = [column("N", "decimal(65,30)", None)];
    let mut integers = vec![vec![json!("12345678901")], vec![json!("123456789012345")]];
    projection(&numbers, &names[..1], &target[..1]).unwrap().normalize(&mut integers, 0).unwrap();
    conn.query_drop(generate_insert_typed(
        &names[..1],
        &types[..1],
        &integers,
        "dbx_numbers",
        "",
        &DatabaseType::Mysql,
        None,
    ))
    .await
    .unwrap();
    assert_eq!(
        conn.query_first::<u64, _>("SELECT COUNT(*) FROM dbx_numbers WHERE N IN (12345678901,123456789012345)")
            .await
            .unwrap(),
        Some(2)
    );
    let cols = vec![
        column("N", "NUMBER", None),
        column("D", "DATE", Some("SYSDATE")),
        column("T", "TIMESTAMP(6)", Some("SYSTIMESTAMP")),
        column("S", "VARCHAR2(20 CHAR)", Some("'SYSDATE'")),
        column("E", "DATE", Some("''")),
        column("Z", "DATE", Some("NULL")),
    ];
    let create = ddl(&cols, "dbx_values");
    conn.query_drop(&create).await.unwrap();
    let names: Vec<_> = cols[..3].iter().map(|c| c.name.clone()).collect();
    let target = [column("N", "decimal(65,30)", None), column("D", "datetime", None), column("T", "datetime(6)", None)];
    let plan = projection(&cols[..3], &names, &target).unwrap();
    let mut rows = vec![vec![
        json!("123456789012345.12345678901234567890123"),
        json!("2025-02-03 14:15:16 AD"),
        json!("2025-02-03 14:15:16.123456 AD"),
    ]];
    plan.normalize(&mut rows, 0).unwrap();
    let types: Vec<_> = cols[..3].iter().map(|c| Some(c.data_type.clone())).collect();
    conn.query_drop(generate_insert_typed(&names, &types, &rows, "dbx_values", "", &DatabaseType::Mysql, None))
        .await
        .unwrap();
    let result: Option<String> = conn
        .query_first("SELECT CONCAT(N,'|',D,'|',T,'|',S,'|',E IS NULL,'|',Z IS NULL) FROM dbx_values")
        .await
        .unwrap();
    assert_eq!(
        result.unwrap(),
        "123456789012345.123456789012345678901230000000|2025-02-03 14:15:16|2025-02-03 14:15:16.123456|SYSDATE|1|1"
    );
    conn.query_drop("INSERT INTO dbx_values () VALUES ()").await.unwrap();
    assert_eq!(
        conn.query_first::<u8, _>("SELECT D IS NOT NULL AND T IS NOT NULL FROM dbx_values WHERE N IS NULL")
            .await
            .unwrap(),
        Some(1)
    );
    let (date, _) = date_default("YYYY-MM-DD", &[]).unwrap();
    conn.query_drop(format!("CREATE TEMPORARY TABLE dates (v VARCHAR(10) {date})")).await.unwrap();
    conn.query_drop("INSERT INTO dates VALUES ()").await.unwrap();
    let (actual, expected): (String, String) =
        conn.query_first("SELECT v, CAST(CURRENT_DATE AS CHAR) FROM dates").await.unwrap().unwrap();
    assert_eq!(actual, expected);
    let extra = [
        column("Y", "DATE", None),
        column("B", "BLOB", None),
        column("F", "VARCHAR2(1)", Some("0")),
        column("G", "VARCHAR2(32)", Some("sys_guid()")),
    ];
    conn.query_drop(ddl(&extra, "dbx_extra")).await.unwrap();
    conn.query_drop("INSERT INTO dbx_extra(Y,B) VALUES ('0001-01-01 12:34:56',REPEAT(0xab,100000))").await.unwrap();
    let checked: Option<String> =
        conn.query_first("SELECT CONCAT(Y,'|',OCTET_LENGTH(B),'|',F,'|',LENGTH(G)) FROM dbx_extra").await.unwrap();
    assert_eq!(checked.as_deref(), Some("0001-01-01 12:34:56|100000|0|32"));
    let codes = [column("category", "VARCHAR2(5)", None), column("variant", "VARCHAR2(1)", Some("'0'"))];
    let mut flag = check("VARIANT IN ('0', '1')");
    flag.name = "CK_FLAG".into();
    let checks = [check("CATEGORY IN ('01', '02', '03', '04')"), flag]
        .iter()
        .map(|c| check_definition(c, &codes, TransferColumnNameCase::Lower).unwrap().unwrap())
        .collect::<Vec<_>>();
    let create = generate_create_table_ddl_with_source_profile(
        &codes,
        "dbx_checks",
        "",
        "",
        &DatabaseType::Mysql,
        &DatabaseType::Oracle,
        None,
        None,
        None,
        true,
        false,
        &Plan { constraints: checks, ..Default::default() },
    )
    .replacen("CREATE TABLE IF NOT EXISTS", "CREATE TEMPORARY TABLE", 1);
    conn.query_drop(create).await.unwrap();
    conn.query_drop("INSERT INTO dbx_checks VALUES ('01','0'),('02','1'),('03','0'),('04','1'),(NULL,DEFAULT)")
        .await
        .unwrap();
    for (values, name) in [("('1','0')", "CK_CODE"), ("('05','1')", "CK_CODE"), ("('01','2')", "CK_FLAG")] {
        let err = conn.query_drop(format!("INSERT INTO dbx_checks VALUES {values}")).await.unwrap_err();
        assert!(matches!(&err, mysql_async::Error::Server(e) if e.code == 3819 && e.message.contains(name)), "{err}");
    }
    let mut adjusted = wide(5, "VARCHAR2(4000 CHAR)");
    fit_varchars(&mut adjusted, 20000, 4, &HashSet::new()).unwrap();
    conn.query_drop(ddl(&adjusted, "dbx_adjusted")).await.unwrap();
    let width = conn.query_first::<u64, _>(CHARSET_WIDTH_SQL).await.unwrap().unwrap();
    assert_eq!(width, 4);
    assert!(check_width(validate_schema(&wide(5, "VARCHAR2(4000 CHAR)")).unwrap(), width).is_err());
    for (n, kind, reason) in [(5, "VARCHAR2(4000 CHAR)", "65535-byte"), (400, "CHAR(30)", "inline record")] {
        let sql = ddl(&wide(n, kind), "dbx_wide");
        let error = create_error(conn.query_drop(sql).await.unwrap_err().to_string());
        assert!(error.contains(reason), "{error}");
    }
    conn.query_drop(ddl(&wide(40, "NVARCHAR2(2000)"), "dbx_text")).await.unwrap();
}
