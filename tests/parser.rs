use bitgranary::{Column, Expr, Kind, Schema, Value};

#[test]
fn quoted_utf8_and_operator_precedence_produce_structured_expressions() {
    let parsed = Expr::parse("city = '鹅''湾' OR score >= +5 AND NOT city IS NULL").unwrap();
    let Expr::Or(left, right) = parsed else {
        panic!("expected OR root")
    };
    assert_eq!(*left, Expr::eq("city", "鹅'湾"));
    let Expr::And(_, rhs) = *right else {
        panic!("expected AND branch")
    };
    assert_eq!(*rhs, Expr::IsNull("city".to_owned()).negate());
}

#[test]
fn in_lists_keep_order_duplicates_nulls_and_negation() {
    let parsed = Expr::parse("score IN (2, 2, 5)").unwrap();
    assert_eq!(
        parsed,
        Expr::InList {
            column: "score".to_owned(),
            values: vec![Value::Integer(2), Value::Integer(2), Value::Integer(5)],
            negate: false,
        }
    );
    let parsed = Expr::parse("score not in (2, NULL, 'x')").unwrap();
    assert_eq!(
        parsed,
        Expr::InList {
            column: "score".to_owned(),
            values: vec![
                Value::Integer(2),
                Value::Null,
                Value::Text("x".to_owned())
            ],
            negate: true,
        }
    );
    let parsed = Expr::parse("city IN ('east', NULL) OR NOT (score NOT IN (1, 9))").unwrap();
    let Expr::Or(left, right) = parsed else {
        panic!("expected OR root")
    };
    assert_eq!(
        *left,
        Expr::InList {
            column: "city".to_owned(),
            values: vec![Value::Text("east".to_owned()), Value::Null],
            negate: false,
        }
    );
    let Expr::Not(inner) = *right else {
        panic!("expected NOT branch")
    };
    assert_eq!(
        *inner,
        Expr::InList {
            column: "score".to_owned(),
            values: vec![Value::Integer(1), Value::Integer(9)],
            negate: true,
        }
    );
}

#[test]
fn malformed_in_lists_fail_before_execution() {
    for input in [
        "score IN",
        "score IN 1, 2",
        "score IN (1, 2",
        "score IN ()",
        "score IN (1,)",
        "score IN (1 2)",
        "score NOT (1, 2)",
    ] {
        assert!(Expr::parse(input).is_err(), "{input}");
    }
    let schema = Schema::new(vec![Column::new("score", Kind::Integer, true).unwrap()]).unwrap();
    assert!(
        Expr::parse("score IN (1, 'wrong type')")
            .unwrap()
            .validate(&schema)
            .is_err()
    );
    assert!(
        Expr::not_in_list("score", Vec::<i32>::new())
            .is_err()
    );
    assert_eq!(
        Expr::in_list("score", [1, 1, 2]).unwrap(),
        Expr::parse("score IN (1, 1, 2)").unwrap()
    );
}

#[test]
fn malformed_values_and_unknown_columns_fail_before_execution() {
    for input in [
        "",
        "city=",
        "city='unterminated",
        "city = 2147483648",
        "score >= -",
        "(score=2",
        "score=3 score=4",
    ] {
        assert!(Expr::parse(input).is_err(), "{input}");
    }
    let schema = Schema::new(vec![Column::new("score", Kind::Integer, true).unwrap()]).unwrap();
    assert!(
        Expr::parse("missing = 1")
            .unwrap()
            .validate(&schema)
            .is_err()
    );
    assert!(
        Expr::parse("score = 'wrong type'")
            .unwrap()
            .validate(&schema)
            .is_err()
    );
}
