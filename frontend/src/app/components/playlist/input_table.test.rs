use super::*;

#[test]
fn inputs_require_their_name_but_can_hide_provider_credentials() {
    let columns = InputColumn::columns();
    let required: Vec<_> = columns.iter().filter(|column| !column.can_hide).map(|column| column.id.as_str()).collect();
    assert_eq!(required, vec!["name"]);
    assert!(columns.iter().any(|column| column.id == "username" && column.can_hide));
}

#[test]
fn collapsing_a_pool_hides_only_its_alias_rows() {
    let pool = Rc::new(ConfigInputDto { id: 7, name: "pool".into(), ..Default::default() });
    let other = Rc::new(ConfigInputDto { id: 8, name: "other".into(), ..Default::default() });
    let alias = Rc::new(ConfigInputAliasDto { id: 1, name: "pool_1".into(), ..Default::default() });
    let rows = vec![
        Rc::new(InputRow::Input(pool.clone())),
        Rc::new(InputRow::Alias(alias.clone(), pool.clone())),
        Rc::new(InputRow::Input(other.clone())),
        Rc::new(InputRow::Alias(alias, other.clone())),
    ];

    assert_eq!(visible_input_rows(&rows, &HashSet::new()).len(), 4);

    let shown = visible_input_rows(&rows, &HashSet::from([7_u16]));
    assert_eq!(shown.len(), 3, "only the collapsed pool's alias row is hidden");
    assert!(shown.iter().all(|row| !matches!(row.as_ref(), InputRow::Alias(_, parent) if parent.id == 7)));
}
