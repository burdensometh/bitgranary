use bitgranary::{Column, Expr, Kind, Schema};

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
fn malformed_values_and_unknown_columns_fail_before_execution() {
    for input in [
        "",
        "city=",
        "city='unterminated",
        "city = 9223372036854775808",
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
