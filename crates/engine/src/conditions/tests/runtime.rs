//! Compatibility of decoded inputs and extension dispatch. These providers only check transport.

use super::*;

fn sources() -> FactSources {
    FactSources {
        connection: pack(),
        script_defaults: None,
        cache: Rc::default(),
    }
}

fn item(function: u16) -> ConditionItem {
    ConditionItem {
        function,
        parameters: Default::default(),
        operator: Operator::Equal,
        comparison: Comparison::Value(0.0),
        flags: Flags::default(),
        run_on: RunOn::Subject,
        reference: None,
        run_on_argument: 0,
    }
}

#[test]
fn converted_parameter_shapes_reach_the_provider_for_each_extension_number() {
    // Parameter shapes follow crates/converter/src/records/deciders/conditions.rs.
    // All values are synthetic. These are dispatch tests, not implementations of the functions.
    let cases: &[(u16, &str)] = &[
        (36, "number"),
        (39, ""),
        (41, ""),
        (45, "form"),
        (66, "form"),
        (79, "form and text"),
        (123, ""),
        (141, ""),
        (143, ""),
        (170, ""),
        (261, "form"),
        (305, ""),
        (407, "two numbers"),
        (447, "text"),
        (449, "form"),
        (465, "form"),
        (497, ""),
        (515, "form"),
        (516, "form"),
        (517, "form"),
        (518, "form"),
        (571, "number"),
        (572, "number"),
        (645, ""),
        (652, "form"),
        (655, ""),
        (664, "number"),
        (674, ""),
        (675, "text"),
        (678, "form"),
        (719, "form"),
        (724, ""),
    ];
    let sources = sources();
    let db = &sources.connection;
    db.execute(
        "INSERT INTO condition_lists VALUES (909, 'TEST', 0, NULL, NULL, 1)",
        [],
    )
    .unwrap();
    let scope = Scope {
        subject: Some(FormId(INSIDE)),
        target: Some(FormId(OUTSIDE)),
        quest: Some(FormId(QUEST)),
        package: Some(FormId(PACKAGE)),
    };
    let mut providers = RuntimeConditions::default();
    for (position, &(id, shape)) in cases.iter().enumerate() {
        let empty = Parameter::default();
        let form = Parameter {
            raw: Some(73),
            form: Some(FormId(73)),
            text: None,
        };
        let text = Parameter {
            text: Some("ExampleName".to_owned()),
            ..Parameter::default()
        };
        let number = Parameter {
            raw: Some(2),
            ..Parameter::default()
        };
        let [a, b] = match shape {
            "" => [empty.clone(), empty],
            "form" => [form, empty],
            "text" => [text, empty],
            "number" => [number, empty],
            "form and text" => [form, text],
            "two numbers" => [
                number,
                Parameter {
                    raw: Some(17),
                    ..empty
                },
            ],
            _ => panic!("unexpected parameter shape"),
        };
        db.execute(
            "INSERT INTO record_conditions VALUES
             (909, 'TEST', 0, ?1, 0, 0, ?2, NULL, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, NULL, 0)",
            params![
                position,
                id,
                a.raw,
                a.form.map(|f| f.0),
                a.text,
                b.raw,
                b.form.map(|f| f.0),
                b.text
            ],
        )
        .unwrap();
        let expected = [a, b];
        providers
            .register(id, move |query| {
                assert_eq!(query.function, id);
                assert_eq!(query.parameters, &expected);
                assert_eq!(query.scope, scope);
                assert!(!query.uses_aliases && !query.uses_package_data);
                Ok(f32::from(id))
            })
            .unwrap();
    }
    let lists = load_lists(db, 909).unwrap();
    let items = lists[0].items.as_ref().unwrap();
    assert_eq!(items.len(), 32);
    let mut world = World::new();
    let before = Moment::now(&mut world);
    world.insert_resource(providers);
    let captured = Moment::now(&mut world);
    world.remove_resource::<RuntimeConditions>();
    let after = Moment::now(&mut world);
    for moment in [&before, &after] {
        let result = evaluate(items, scope, &Functions(&sources.facts(moment)));
        assert_eq!(result.unknowns.len(), items.len());
        assert!(
            result
                .unknowns
                .iter()
                .all(|gap| gap.reason == UnknownReason::Function)
        );
    }
    let functions = sources.facts(&captured);
    let full = evaluate(items, scope, &Functions(&functions));
    assert_eq!(
        evaluate_until_failed(items, scope, &Functions(&functions)),
        full
    );
    assert_eq!(full.strict(), Ok(true));
}

#[test]
fn providers_cannot_override_rules_and_updates_leave_earlier_moments_intact() {
    let mut providers = RuntimeConditions::default();
    assert_eq!(
        providers.register(72, |_| Ok(0.0)),
        Err(ProviderError::BuiltIn(72))
    );
    providers.register(9999, |_| Ok(0.0)).unwrap();
    assert_eq!(
        providers.register(9999, |_| Ok(1.0)),
        Err(ProviderError::Occupied(9999))
    );
    let mut world = World::new();
    world.insert_resource(providers);
    let first = Moment::now(&mut world);
    {
        let mut registry = world.resource_mut::<RuntimeConditions>();
        assert!(registry.remove(9999));
        assert!(!registry.remove(9999));
        registry.register(9999, |_| Ok(1.0)).unwrap();
    }
    let second = Moment::now(&mut world);
    let sources = sources();
    let ask = |moment| {
        evaluate(
            &[item(9999)],
            Scope::default(),
            &Functions(&sources.facts(moment)),
        )
        .strict()
    };
    assert_eq!(ask(&first), Ok(true));
    assert_eq!(ask(&second), Ok(false));
}

#[test]
fn extensions_observe_resolved_scope_and_leave_comparisons_to_the_evaluator() {
    let sources = sources();
    let mut providers = RuntimeConditions::default();
    providers
        .register(9999, |query| {
            assert_eq!(query.scope.subject, Some(FormId(GUARD)));
            assert_eq!(query.scope.target, Some(FormId(OUTSIDE)));
            assert!(query.uses_aliases && query.uses_package_data);
            assert_eq!(query.parameters[0], Parameter::default());
            Ok(10.0)
        })
        .unwrap();
    let facts = EngineFacts::new(&sources.connection, None, None).with_providers(&providers);
    let scope = Scope {
        subject: Some(FormId(INSIDE)),
        target: Some(FormId(GUARD)),
        ..Scope::default()
    };
    let ask = |item| evaluate(&[item], scope, &Functions(&facts));
    let mut test = item(9999);
    test.run_on = RunOn::Reference;
    test.reference = Some(FormId(OUTSIDE));
    test.flags = Flags(
        Flags::USE_ALIASES.0
            | Flags::USE_PACKAGE_DATA.0
            | Flags::SWAP_SUBJECT_TARGET.0
            | Flags::USE_GLOBAL.0,
    );
    test.comparison = Comparison::Global(FormId(GLOBAL));
    test.operator = Operator::Greater;
    assert_eq!(ask(test.clone()).strict(), Ok(true));
    test.operator = Operator::Less;
    assert_eq!(ask(test.clone()).strict(), Ok(false));
    test.comparison = Comparison::Missing;
    assert_eq!(
        ask(test.clone()).unknowns[0].reason,
        UnknownReason::ComparisonMissing
    );
    test.reference = None;
    assert_eq!(
        ask(test).unknowns[0].reason,
        UnknownReason::ReferenceMissing
    );
}

#[test]
fn absent_inputs_and_nonfinite_values_never_become_false() {
    let sources = sources();
    let mut registry = RuntimeConditions::default();
    let missing = UnknownReason::ParameterMissing(0);
    registry.register(9999, move |_| Err(missing)).unwrap();
    registry.register(9998, |_| Ok(f32::NAN)).unwrap();
    registry.register(9997, |_| Ok(f32::INFINITY)).unwrap();
    let facts = EngineFacts::new(&sources.connection, None, None).with_providers(&registry);
    let result = evaluate(
        &[item(9999), item(9998), item(9997)],
        Scope::default(),
        &Functions(&facts),
    );
    assert_eq!(result.verdict, Verdict::Unknown);
    assert_eq!(result.unknowns.len(), 3);
    assert_eq!(result.unknowns[0].reason, missing);
    assert!(
        result.unknowns[1..]
            .iter()
            .all(|gap| matches!(gap.reason, UnknownReason::Fact(_)))
    );
}
