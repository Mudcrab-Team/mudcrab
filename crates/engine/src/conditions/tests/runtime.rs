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
        assert!(result.unknowns.iter().all(|gap| match gap.function {
            261 =>
                gap.reason == UnknownReason::Fact("the directed relationship between the actors"),
            465 => gap.reason == UnknownReason::Fact("the inventory keyword count"),
            447 | 645 | 675 =>
                gap.reason == UnknownReason::Fact("the requested animation variable and type"),
            571 | 572 => gap.reason == UnknownReason::Fact("the spell at this casting source"),
            497 => gap.reason == UnknownReason::ParameterMissing(0),
            _ => gap.reason == UnknownReason::Function,
        }));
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
            assert_eq!(query.scope.subject, Some(FormId(OUTSIDE)));
            assert_eq!(query.scope.target, Some(FormId(GUARD)));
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
    test.flags = Flags(Flags::USE_ALIASES.0 | Flags::USE_PACKAGE_DATA.0 | Flags::USE_GLOBAL.0);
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

fn read_input(
    sources: &FactSources,
    moment: &Moment,
    subject: Option<FormId>,
    test: &ConditionItem,
) -> Result<f32, UnknownReason> {
    use condition_rules::Facts;
    Functions(&sources.facts(moment)).function(Call {
        item: test,
        scope: Scope {
            subject,
            ..Scope::default()
        },
    })
}

#[test]
fn graph_inputs_are_typed_and_bound_to_the_captured_reference() {
    use crate::actor_drive::ActorDrive;
    use crate::world::components::FormId as PlacedId;
    let sources = sources();
    let mut world = World::new();
    let actor = FormId(INSIDE);
    let mut registry = RuntimeConditions::default();
    registry.inputs_mut().set_graph(
        actor,
        HashMap::from([
            ("Injured".into(), AnimationValue::Bool(false)),
            ("Index".into(), AnimationValue::Int(-3)),
            ("Weight".into(), AnimationValue::Float(0.25)),
        ]),
    );
    world.insert_resource(registry);
    let entity = world.spawn((PlacedId(INSIDE), ActorDrive::new(24.0))).id();
    let first = Moment::now(&mut world);
    world.despawn(entity);
    world
        .resource_mut::<RuntimeConditions>()
        .inputs_mut()
        .set_graph(
            actor,
            HashMap::from([("Injured".into(), AnimationValue::Bool(true))]),
        );
    let next = Moment::now(&mut world);
    let read = |moment, id, function, name: &str| {
        let mut test = item(function);
        test.parameters[0].text = Some(name.to_owned());
        read_input(&sources, moment, id, &test)
    };
    assert_eq!(read(&first, Some(actor), 447, "Speed"), Ok(24.0));
    assert!(read(&next, Some(actor), 447, "Speed").is_err());
    assert_eq!(read(&first, Some(actor), 447, "Weight"), Ok(0.25));
    assert_eq!(read(&first, Some(actor), 675, "Index"), Ok(-3.0));
    assert_eq!(read(&first, Some(actor), 675, "Injured"), Ok(0.0));
    assert_eq!(read(&first, Some(actor), 645, ""), Ok(0.0));
    assert_eq!(read(&next, Some(actor), 645, ""), Ok(1.0));
    assert!(read(&first, Some(actor), 447, "Index").is_err());
    assert!(read(&first, Some(actor), 675, "Weight").is_err());
    assert!(read(&first, Some(FormId(OUTSIDE)), 645, "").is_err());
    assert_eq!(read(&first, None, 645, ""), Err(UnknownReason::NoSubject));
    assert_eq!(
        read(&first, Some(actor), 675, ""),
        Err(UnknownReason::ParameterMissing(0))
    );
}

#[test]
fn keyword_counts_need_a_complete_inventory_and_preserve_zero() {
    let sources = sources();
    let mut registry = RuntimeConditions::default();
    let key = FormId(KEYWORD);
    let stack = |count| InventoryStack {
        count,
        keywords: HashSet::from([key]),
    };
    registry
        .inputs_mut()
        .set_inventory(FormId(INSIDE), vec![stack(2), stack(5)]);
    registry.inputs_mut().set_inventory(FormId(OUTSIDE), vec![]);
    registry
        .inputs_mut()
        .set_inventory(FormId(GUARD), vec![stack(u32::MAX), stack(1)]);
    let mut world = World::new();
    world.insert_resource(registry);
    let captured = Moment::now(&mut world);
    let mut test = item(465);
    let read = |id, test: &ConditionItem| read_input(&sources, &captured, Some(FormId(id)), test);
    assert_eq!(read(INSIDE, &test), Err(UnknownReason::ParameterMissing(0)));
    test.parameters[0].form = Some(key);
    assert_eq!(read(INSIDE, &test), Ok(7.0));
    assert_eq!(read(OUTSIDE, &test), Ok(0.0));
    assert!(read(GUARD, &test).is_err());
    assert!(read(0x999, &test).is_err());
    test.parameters[0].form = Some(FormId(0x888));
    assert_eq!(read(INSIDE, &test), Ok(0.0));
    test.flags = Flags::USE_ALIASES;
    assert!(read(INSIDE, &test).is_err());
}

#[test]
fn weekdays_require_an_anchor_and_follow_midnight_across_a_week() {
    let sources = sources();
    let mut world = World::new();
    let ask = |world: &mut World| read_input(&sources, &Moment::now(world), None, &item(170));
    world.insert_resource(GameClock {
        hour: 23.0,
        days: 0.0,
        timescale: 1.0,
    });
    assert_eq!(ask(&mut world), Err(UnknownReason::Function));
    let mut registry = RuntimeConditions::default();
    registry.inputs_mut().set_calendar(Weekday::Saturday, 3.0);
    world.insert_resource(registry);
    assert_eq!(ask(&mut world), Ok(6.0));
    world.resource_mut::<GameClock>().advance(3600.0);
    assert_eq!(ask(&mut world), Ok(0.0));
    world.remove_resource::<GameClock>();
    assert_eq!(ask(&mut world), Ok(2.0));
    world
        .resource_mut::<RuntimeConditions>()
        .inputs_mut()
        .set_calendar(Weekday::Monday, 1.5);
    assert!(ask(&mut world).is_err());
    world
        .resource_mut::<RuntimeConditions>()
        .register(170, |_| Ok(4.0))
        .unwrap();
    assert_eq!(ask(&mut world), Ok(4.0));
}

#[test]
fn inventory_fallback_counts_distinct_entries_and_script_changes_once() {
    let connection = pack_with_items();
    let keyword = 0x443;
    insert(&connection, keyword, "KYWD", vec![]);
    // A second item is added only by a script. A matching leveled item stays uncertain.
    insert(&connection, 0x444, "MISC", vec![(*b"KWDA", link(keyword))]);
    let mark = |id, kind| {
        connection
            .execute("DELETE FROM records WHERE form_id = ?1", [id])
            .unwrap();
        insert(&connection, id, kind, vec![(*b"KWDA", link(keyword))]);
    };
    mark(KEY, "KEYM");
    let mut scripts = WorldState::default();
    scripts.items.insert((IN_CHEST, KEY), -1);
    scripts.items.insert((IN_CHEST, 0x444), 6);
    let facts = EngineFacts::new(&connection, Some(&scripts), None);
    let count =
        |facts: &EngineFacts| facts.inventory_keyword_count(FormId(IN_CHEST), FormId(keyword));
    assert_eq!(count(&facts), Some(8));
    assert_eq!(
        facts.inventory_keyword_count(FormId(ALIVE), FormId(keyword)),
        Some(1)
    );
    assert!(facts.take_faults().is_empty());
    mark(GEM, "MISC");
    assert_eq!(count(&EngineFacts::new(&connection, None, None)), None);
}

#[test]
fn explicit_inventory_and_unknown_callbacks_take_priority_over_the_pack() {
    use condition_rules::Facts;
    let connection = pack_with_items();
    let keyword = FormId(0x445);
    insert(&connection, keyword.0, "KYWD", vec![]);
    let mut query = item(465);
    query.parameters[0].form = Some(keyword);
    let call = Call {
        item: &query,
        scope: Scope {
            subject: Some(FormId(IN_CHEST)),
            ..Scope::default()
        },
    };
    let mut providers = RuntimeConditions::default();
    let ask = |providers: &RuntimeConditions| {
        let facts = EngineFacts::new(&connection, None, None).with_providers(providers);
        Functions(&facts).function(call)
    };
    providers.inputs_mut().set_inventory(FormId(ALIVE), vec![]);
    assert_eq!(ask(&providers), Ok(0.0));
    providers.inputs_mut().set_inventory(
        FormId(IN_CHEST),
        vec![InventoryStack {
            count: 9,
            keywords: HashSet::from([keyword]),
        }],
    );
    assert_eq!(ask(&providers), Ok(9.0));
    let missing = UnknownReason::Fact("a missing plugin snapshot");
    providers.register(465, move |_| Err(missing)).unwrap();
    assert_eq!(ask(&providers), Err(missing));
}

#[test]
fn affordability_requires_a_known_actor_wallet_and_faction_argument() {
    use condition_rules::Facts;
    let connection = pack_with_items();
    let ask = |id, parameter: Parameter| {
        let mut test = item(497);
        test.parameters[0] = parameter;
        let facts = EngineFacts::new(&connection, None, None);
        Functions(&facts).function(Call {
            item: &test,
            scope: Scope {
                subject: Some(FormId(id)),
                ..Scope::default()
            },
        })
    };
    let omitted = Parameter {
        raw: Some(0),
        ..Parameter::default()
    };
    assert_eq!(
        ask(ALIVE, omitted.clone()),
        Err(UnknownReason::Fact("the gold"))
    );
    insert(&connection, 0xF, "MISC", vec![]);
    insert(&connection, 0x471, "FACT", vec![]);
    assert_eq!(ask(ALIVE, omitted.clone()), Ok(1.0));
    assert_eq!(
        ask(
            ALIVE,
            Parameter {
                raw: Some(0x471),
                form: Some(FormId(0x471)),
                text: None
            }
        ),
        Ok(1.0)
    );
    assert!(ask(IN_CHEST, omitted).is_err());
    assert_eq!(
        ask(ALIVE, Parameter::default()),
        Err(UnknownReason::ParameterMissing(0))
    );
}

#[test]
fn equipped_metadata_is_scoped_to_actor_slot_and_moment() {
    let sources = sources();
    let actor = FormId(INSIDE);
    let keyword = FormId(NORD);
    let mut world = World::new();
    let mut registry = RuntimeConditions::default();
    let slots = [
        (
            SpellSlot::Left,
            CastingType::Constant,
            DeliveryType::Caster,
            0,
            0.0,
            0.0,
        ),
        (
            SpellSlot::Right,
            CastingType::FireAndForget,
            DeliveryType::Aimed,
            1,
            1.0,
            2.0,
        ),
        (
            SpellSlot::Voice,
            CastingType::Concentration,
            DeliveryType::Location,
            2,
            2.0,
            4.0,
        ),
    ];
    for (slot, casting, delivery, raw, _, _) in slots {
        registry.inputs_mut().set_spell(
            actor,
            slot,
            Some(EquippedSpell {
                casting,
                delivery,
                keywords: (raw == 1).then(|| HashSet::from([keyword])),
            }),
        );
    }
    world.insert_resource(registry);
    let before = Moment::now(&mut world);
    world
        .resource_mut::<RuntimeConditions>()
        .inputs_mut()
        .set_spell(actor, SpellSlot::Right, None);
    let after = Moment::now(&mut world);
    world
        .resource_mut::<RuntimeConditions>()
        .inputs_mut()
        .remove_reference(actor);
    let gone = Moment::now(&mut world);
    for (_, _, _, raw, casting, delivery) in slots {
        for (id, expected) in [(571, casting), (572, delivery)] {
            let mut test = item(id);
            test.parameters[0].raw = Some(raw);
            assert_eq!(
                read_input(&sources, &before, Some(actor), &test),
                Ok(expected)
            );
            assert!(read_input(&sources, &before, Some(FormId(OUTSIDE)), &test).is_err());
            assert_eq!(
                read_input(&sources, &after, Some(actor), &test).is_ok(),
                raw != 1
            );
            assert!(read_input(&sources, &gone, Some(actor), &test).is_err());
            test.flags = Flags::USE_PACKAGE_DATA;
            assert!(read_input(&sources, &before, Some(actor), &test).is_err());
        }
    }
    let facts = sources.facts(&before);
    assert_eq!(facts.equipped_item_type(actor, 1), Some(9));
    assert_eq!(facts.has_equipped_spell(actor, 2), Some(true));
    assert_eq!(
        facts.equipped_spell_has_keyword(actor, 1, keyword),
        Some(true)
    );
    assert_eq!(facts.equipped_spell_has_keyword(actor, 0, keyword), None);
    for raw in [None, Some(3), Some(u32::MAX)] {
        let mut test = item(571);
        test.parameters[0].raw = raw;
        assert!(read_input(&sources, &before, Some(actor), &test).is_err());
    }
}

#[test]
fn current_load_and_procedure_require_actor_observations() {
    let sources = sources();
    let actor = FormId(INSIDE);
    let mut world = World::new();
    world.insert_resource(RuntimeConditions::default());
    for (weight, temporary, current, expected_load, expected_code) in [
        (11.0, Some(54), Some(6), Ok(1.0), 54.0),
        (10.0, None, Some(0), Ok(0.0), 0.0),
        (9.0, Some(55), Some(9), Ok(0.0), -1.0),
        (
            f32::NAN,
            None,
            None,
            Err(UnknownReason::Fact("inventory weight and carry weight")),
            -1.0,
        ),
    ] {
        {
            let mut registry = world.resource_mut::<RuntimeConditions>();
            let inputs = registry.inputs_mut();
            inputs.set_load(actor, Some((weight, 10.0)));
            inputs.set_procedures(actor, Some(ProcedureState::Running { temporary, current }));
        }
        let moment = Moment::now(&mut world);
        assert_eq!(
            read_input(&sources, &moment, Some(actor), &item(734)),
            expected_load
        );
        assert_eq!(
            read_input(&sources, &moment, Some(actor), &item(143)),
            Ok(expected_code)
        );
        for id in [143, 734] {
            assert!(read_input(&sources, &moment, Some(FormId(OUTSIDE)), &item(id)).is_err());
        }
    }
    world
        .resource_mut::<RuntimeConditions>()
        .inputs_mut()
        .set_procedures(actor, Some(ProcedureState::NoProcess));
    let before = Moment::now(&mut world);
    world
        .resource_mut::<RuntimeConditions>()
        .inputs_mut()
        .remove_reference(actor);
    let after = Moment::now(&mut world);
    assert_eq!(
        read_input(&sources, &before, Some(actor), &item(143)),
        Ok(-1.0)
    );
    assert!(read_input(&sources, &after, Some(actor), &item(143)).is_err());
}

#[test]
fn console_observations_bind_only_the_named_subject_and_event_slot() {
    use crate::console::{ConsoleState, execute_line};
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("skyrim_world.db");
    let db = pack();
    db.execute_batch(
        "INSERT INTO condition_lists VALUES (909, 'TEST', 0, NULL, NULL, 1);
         INSERT INTO record_conditions VALUES
            (909, 'TEST', 0, 0, 0, 0, 1.0, NULL, 45, 514, 514, NULL, 0, NULL, NULL, 3, NULL, 0),
            (909, 'TEST', 0, 1, 0, 0, 0.0, NULL, 141, 0, NULL, NULL, 0, NULL, NULL, 7, NULL, 7);",
    )
    .unwrap();
    db.execute("VACUUM INTO ?1", [path.to_str().unwrap()])
        .unwrap();
    let mut app = App::new();
    app.init_resource::<ConsoleState>()
        .insert_resource(EngineConfig {
            assets_dir: directory.path().to_owned(),
            ..default()
        });
    register_condition_commands(&mut app);
    let mut ask = |line| {
        app.world_mut()
            .resource_mut::<ConsoleState>()
            .scrollback
            .clear();
        execute_line(app.world_mut(), line);
        app.world().resource::<ConsoleState>().scrollback.join("\n")
    };
    let full = ask(
        "EvaluateConditions 38D 200 combat.200=201 detected.201.202=1 event.7=202 speaking.202=0",
    );
    assert!(full.contains("list 0: true"), "{full}");
    let next = ask("EvaluateConditions 38D 200");
    assert!(
        next.contains("CombatTarget") && next.contains("EventData"),
        "{next}"
    );
    let wrong = ask(
        "EvaluateConditions 38D 200 combat.200=201 detected.202.201=1 event.8=202 speaking.202=0",
    );
    assert!(
        wrong.contains("list 0: unknown") && wrong.contains("EventData"),
        "{wrong}"
    );
    for bad in [
        "combat.0=1",
        "combat.1=xyz",
        "event.x=1",
        "speaking.2=2",
        "other.1=1",
    ] {
        assert!(scenario::console_scenario(&[bad]).is_err());
    }
    assert!(scenario::console_scenario(&["combat.1=2", "combat.01=3"]).is_err());
}

#[test]
fn a_scenario_keeps_directed_facts_distinct_and_preserves_missing_data() {
    use condition_rules::Facts;
    let sources = sources();
    let a = FormId(INSIDE);
    let b = FormId(OUTSIDE);
    let mut state = scenario::console_scenario(&[
        "intimidatable.200=0",
        "relation.200.201=3",
        "attack-desire.200.201=2.5",
        "hostile.200.201=0",
        "action.200=0",
        "last-hostile=201",
        "dual.200=1",
        "replaced.200.left=3",
        "replaced.201.right=-1",
    ])
    .unwrap()
    .unwrap();
    let actor = state.actors.get_mut(&a).unwrap();
    actor.disease_sources = Some(vec![false, true]);
    actor.crime_faction = Some(FormId(81));
    actor.clothing = Some(25.5);
    state.actors.entry(b).or_default().crime_faction = Some(FormId(81));
    state
        .clearance
        .insert(b, [Some(0.0), Some(4.0), Some(5.0), Some(6.0)]);
    state
        .legacy
        .insert(b, HashMap::from([("Old".to_owned(), 1.5)]));
    let mut providers = RuntimeConditions::default();
    providers.register(45, |_| Ok(1.0)).unwrap();
    let facts = EngineFacts::new(&sources.connection, None, None)
        .with_providers(&providers)
        .with_scenario(state);
    let ask = |id, from, to, raw| {
        let mut test = item(id);
        test.parameters[0].form = Some(to);
        test.parameters[0].raw = Some(raw);
        test.parameters[1].text = Some("Old".into());
        Functions(&facts).function(Call {
            item: &test,
            scope: Scope {
                subject: Some(from),
                ..Scope::default()
            },
        })
    };
    for (id, expected) in [
        (45, 1.0),
        (66, 2.5),
        (449, 3.0),
        (719, 0.0),
        (39, 1.0),
        (41, 25.5),
        (79, 1.5),
        (305, 0.0),
        (515, 0.0),
        (516, 4.0),
        (517, 5.0),
        (518, 6.0),
        (652, 1.0),
        (655, 0.0),
        (664, 3.0),
        (674, 0.0),
        (724, 1.0),
    ] {
        assert_eq!(ask(id, a, b, 0), Ok(expected), "{id}");
    }
    assert_eq!(ask(674, b, a, 0), Ok(1.0));
    for id in [66, 719, 39, 41, 79, 305, 515, 655, 724] {
        assert!(ask(id, b, a, 0).is_err(), "{id}");
    }
    assert!(ask(664, a, b, 1).is_err());
    assert_eq!(ask(664, b, a, 1), Ok(-1.0));
    assert!(ask(664, b, a, 0).is_err());
    assert!(ask(36, a, b, 0).is_err());
}

#[test]
fn attack_desire_preserves_direction_and_rejects_bad_inputs() {
    for arg in [
        "attack-desire.1.2=NaN",
        "attack-desire.1.2=inf",
        "attack-desire.0.1=1",
        "attack-desire.1.2=1e100",
    ] {
        assert!(scenario::console_scenario(&[arg]).is_err(), "{arg}");
    }
    let first = "attack-desire.1.2=0";
    assert!(scenario::console_scenario(&[first, "attack-desire.01.02=2"]).is_err());
    let state = scenario::console_scenario(&[first, "attack-desire.2.1=-1"])
        .unwrap()
        .unwrap();
    let a = FormId(1);
    let b = FormId(2);
    assert_eq!(state.pairs[&(a, b)].attack_desire, Some(0.0));
    assert_eq!(state.pairs[&(b, a)].attack_desire, Some(-1.0));
    assert_eq!(state.pairs[&(a, b)].hostile, None);
}

#[test]
fn explicit_greetings_and_hit_forecasts_have_independent_scopes() {
    let sources = sources();
    let state = scenario::console_scenario(&["greeter=200", "survives.201=0"])
        .unwrap()
        .unwrap();
    let moment = Moment::default();
    let facts = sources.facts(&moment).with_scenario(state);
    let ask = |function, subject, target| {
        let mut test = item(function);
        test.parameters[0].form = Some(FormId(target));
        condition_rules::Facts::function(
            &Functions(&facts),
            Call {
                item: &test,
                scope: Scope {
                    subject: Some(FormId(subject)),
                    ..Scope::default()
                },
            },
        )
    };
    assert_eq!(ask(123, INSIDE, OUTSIDE), Ok(1.0));
    assert_eq!(ask(123, OUTSIDE, INSIDE), Ok(0.0));
    assert!(ask(141, INSIDE, OUTSIDE).is_err());
    assert_eq!(ask(678, PLAYER_REFERENCE, OUTSIDE), Ok(1.0));
    assert!(ask(678, PLAYER_REFERENCE, INSIDE).is_err());
    assert!(ask(678, INSIDE, OUTSIDE).is_err());
}

#[test]
fn combat_flags_and_package_filter_are_independent_of_a_selected_target() {
    use condition_rules::Facts;
    let sources = sources();
    let mut live = RuntimeConditions::default();
    let actor = FormId(INSIDE);
    let c = live.inputs_mut().activity_mut();
    c.set_opponent(actor, Some(FormId(OUTSIDE)));
    c.references.entry(actor).or_default().in_combat = Some(true);
    let scenario = scenario::console_scenario(&[
        "combat.200=none",
        "combat-state.200=1",
        "ignoring-combat.200=1",
        "combat-state.201=2",
        "in-combat.201=0",
        "in-combat.14=1",
        "ignoring-combat.14=0",
    ])
    .unwrap()
    .unwrap();
    let facts = EngineFacts::new(&sources.connection, None, None)
        .with_providers(&live)
        .with_scenario(scenario);
    let ask = |who, arg| {
        let mut test = item(289);
        test.parameters[0].raw = Some(arg);
        Functions(&facts).function(Call {
            item: &test,
            scope: Scope {
                subject: Some(FormId(who)),
                ..Scope::default()
            },
        })
    };
    assert_eq!(facts.opponent(actor), Some(None));
    assert_eq!(facts.activity(actor, Activity::CombatState), Some(1.0));
    assert_eq!(ask(INSIDE, 0), Ok(1.0));
    assert_eq!(ask(INSIDE, 1), Ok(0.0));
    assert_eq!(ask(PLAYER_REFERENCE, 1), Ok(1.0));
    assert_eq!(
        facts.activity(FormId(OUTSIDE), Activity::CombatState),
        Some(2.0)
    );
    assert_eq!(ask(OUTSIDE, 1), Ok(0.0));
    for bad in [
        "in-combat.200=2",
        "combat-state.14=3",
        "ignoring-combat.201=-1",
    ] {
        assert!(scenario::console_scenario(&[bad]).is_err());
    }
    assert!(scenario::console_scenario(&["combat-state.14=1", "combat-state.14=0"]).is_err());
}

#[test]
fn location_comparisons_are_scoped_to_the_actor_kind_and_location() {
    let sources = sources();
    let mut live = RuntimeConditions::default();
    let player = FormId(PLAYER_REFERENCE);
    let location = FormId(TOWN);
    let c = live.inputs_mut().activity_mut();
    c.editor_matches.insert((player, location), true);
    c.current_matches.insert((player, location), true);
    let scenario = scenario::console_scenario(&["editor-match.14.106=0", "current-match.14.107=0"])
        .unwrap()
        .unwrap();
    let facts = EngineFacts::new(&sources.connection, None, None)
        .with_providers(&live)
        .with_scenario(scenario);
    assert_eq!(facts.is_placed_in_location(player, location), Some(false));
    assert_eq!(facts.is_in_location(player, location), Some(true));
    assert_eq!(facts.is_in_location(player, FormId(HOLD)), Some(false));
    assert_eq!(facts.is_placed_in_location(player, FormId(HOLD)), None);
    assert_eq!(facts.placed_location(player), None);
    assert_eq!(
        facts.is_placed_in_location(FormId(INSIDE), location),
        Some(true)
    );
    live.inputs_mut().remove_reference(player);
    let c = live.inputs_mut().activity_mut();
    assert!(c.current_matches.is_empty() && c.editor_matches.is_empty());
}

#[test]
fn a_supplied_combat_target_changes_only_the_observed_actors_activity() {
    let sources = sources();
    insert(&sources.connection, OUTSIDE, "ACHR", vec![]);
    let scenario = scenario::console_scenario(&["combat.200=201"])
        .unwrap()
        .unwrap();
    let facts = EngineFacts::new(&sources.connection, None, None).with_scenario(scenario);
    for activity in [Activity::InCombat, Activity::CombatState] {
        assert_eq!(facts.activity(FormId(INSIDE), activity), Some(1.0));
        assert_eq!(facts.activity(FormId(OUTSIDE), activity), Some(0.0));
    }
    assert_eq!(
        facts.activity(FormId(INSIDE), Activity::CombatTargetKeyword),
        None
    );
}

#[test]
fn a_fight_without_a_named_opponent_leaves_its_target_and_group_open() {
    let sources = sources();
    insert(&sources.connection, INSIDE, "ACHR", vec![]);
    insert(&sources.connection, OUTSIDE, "ACHR", vec![]);
    let scenario = scenario::console_scenario(&[
        "in-combat.200=1",
        "combat-state.201=2",
        "in-combat.14=1",
        "combat.14=none",
    ])
    .unwrap()
    .unwrap();
    let idle = EngineFacts::new(&sources.connection, None, None);
    let facts = EngineFacts::new(&sources.connection, None, None).with_scenario(scenario);
    let of_fight = [
        Activity::CombatTarget,
        Activity::CombatTargetKeyword,
        Activity::CombatGroupMembers,
    ];
    for activity in of_fight {
        for actor in [INSIDE, OUTSIDE] {
            assert_eq!(facts.activity(FormId(actor), activity), None);
            assert_eq!(idle.activity(FormId(actor), activity), Some(0.0));
        }
    }
    let player = FormId(PLAYER_REFERENCE);
    let of_player = of_fight.map(|activity| facts.activity(player, activity));
    assert_eq!(of_player, [Some(0.0), None, None]);
}

#[test]
fn a_dead_actor_has_an_unknown_killer() {
    let sources = sources();
    insert(&sources.connection, INSIDE, "ACHR", vec![]);
    let scenario = scenario::console_scenario(&["dead.200=1"])
        .unwrap()
        .unwrap();
    let idle = EngineFacts::new(&sources.connection, None, None);
    let facts = EngineFacts::new(&sources.connection, None, None).with_scenario(scenario);
    let ask = |facts: &EngineFacts<'_>| facts.activity(FormId(INSIDE), Activity::Killer);
    assert_eq!((ask(&idle), ask(&facts)), (Some(0.0), None));
}

#[test]
fn camera_event_uses_explicit_target_and_separates_categories_from_distance() {
    let sources = sources();
    let state = scenario::console_scenario(&[
        "camera=200",
        "clearance.200=0,50,-,120",
        "distance=23.5",
        "camera-action=3",
        "projectile=4",
        "delivery=2",
        "casting=1",
    ])
    .unwrap()
    .unwrap();
    let facts = EngineFacts::new(&sources.connection, None, None).with_scenario(state);
    let ask = |function, first, second| {
        let mut test = item(function);
        test.parameters[0].raw = Some(first);
        test.parameters[1].raw = second;
        condition_rules::Facts::function(
            &Functions(&facts),
            Call {
                item: &test,
                scope: Scope::default(),
            },
        )
    };
    assert_eq!(ask(407, 4, None), Ok(23.5));
    for (selector, value) in [(6, 3), (18, 4), (19, 2), (20, 1)] {
        assert_eq!(ask(407, selector, Some(value)), Ok(1.0));
        assert_eq!(ask(407, selector, Some(value + 1)), Ok(0.0));
        assert_eq!(
            ask(407, selector, None),
            Err(UnknownReason::ParameterMissing(1))
        );
    }
    assert!(ask(407, 999, None).is_err());
    assert_eq!(ask(515, 0, None), Ok(0.0));
    assert_eq!(ask(516, 0, None), Ok(50.0));
    assert!(ask(517, 0, None).is_err());
    assert_eq!(ask(518, 0, None), Ok(120.0));
    assert!(matches!(ask(36, 0, None), Err(UnknownReason::Unsettled(_))));
    for bad in [
        "distance=NaN",
        "distance=-1",
        "clearance.200=1,2,3",
        "clearance.200=0,inf,5,6",
    ] {
        assert!(scenario::console_scenario(&[bad]).is_err());
    }
}

#[test]
fn observed_clock_and_view_are_scoped_to_one_evaluation() {
    let sources = sources();
    let mut providers = RuntimeConditions::default();
    providers.inputs_mut().set_calendar(Weekday::Monday, 2.0);
    let base = || {
        EngineFacts::new(&sources.connection, None, Some(9.0))
            .with_providers(&providers)
            .with_days(Some(2.0))
    };
    let observed = scenario::console_scenario(&["hour=18.25", "weekday=6", "first-person=0"])
        .unwrap()
        .unwrap();
    let facts = base().with_scenario(observed);
    let query = |facts: &EngineFacts<'_>, id| {
        condition_rules::Facts::function(
            &Functions(facts),
            Call {
                item: &item(id),
                scope: Scope::default(),
            },
        )
    };
    assert_eq!(query(&facts, 170), Ok(6.0));
    assert_eq!(query(&facts, 391), Ok(0.0));
    assert_eq!(query(&facts, 18), Ok(18.25));
    assert_eq!(facts.global_value(FormId(GAME_HOUR)), Some(18.25));
    assert_eq!(facts.hours(), Some(66.25));
    let next = facts.with_scenario(ConditionScenario::default());
    assert_eq!(query(&next, 170), Ok(3.0));
    assert!(query(&next, 391).is_err());
    assert_eq!(next.hours(), Some(57.0));
    let midnight = scenario::console_scenario(&["weekday=0", "hour=0", "first-person=1"])
        .unwrap()
        .unwrap();
    let other = base().with_scenario(midnight);
    assert_eq!(query(&other, 170), Ok(0.0));
    assert_eq!(query(&other, 391), Ok(1.0));
    assert_eq!(other.hour(), Some(0.0));
    for arg in [
        "weekday=7",
        "weekday=-1",
        "hour=NaN",
        "hour=-1",
        "hour=24",
        "hour=23.99999999",
        "first-person=3",
    ] {
        assert!(scenario::console_scenario(&[arg]).is_err(), "{arg}");
    }
    for arg in ["weekday=2", "hour=3", "first-person=1"] {
        assert!(scenario::console_scenario(&[arg, arg]).is_err());
    }
}

#[test]
fn observed_actor_fields_are_local_and_missing_values_can_fall_back() {
    let sources = sources();
    let mut runtime = RuntimeConditions::default();
    runtime
        .inputs_mut()
        .set_load(FormId(OUTSIDE), Some((12.0, 5.0)));
    let observed = scenario::console_scenario(&[
        "injured.200=1",
        "diseased.200=0",
        "procedure.200=-1",
        "clothing.200=35.5",
        "load.200=10,10",
        "speaking.200=0",
    ])
    .unwrap()
    .unwrap();
    let mut conflicting = observed.clone();
    conflicting
        .actors
        .get_mut(&FormId(INSIDE))
        .unwrap()
        .disease_sources = Some(vec![true]);
    let facts = EngineFacts::new(&sources.connection, None, None)
        .with_providers(&runtime)
        .with_scenario(observed);
    let ask = |facts: &EngineFacts<'_>, id, actor| {
        condition_rules::Facts::function(
            &Functions(facts),
            Call {
                item: &item(id),
                scope: Scope {
                    subject: Some(FormId(actor)),
                    ..Scope::default()
                },
            },
        )
    };
    for (id, value) in [
        (645, 1.0),
        (39, 0.0),
        (143, -1.0),
        (41, 35.5),
        (141, 0.0),
        (734, 0.0),
    ] {
        assert_eq!(ask(&facts, id, INSIDE), Ok(value));
        if id != 734 {
            assert!(ask(&facts, id, OUTSIDE).is_err());
        }
    }
    assert_eq!(ask(&facts, 734, OUTSIDE), Ok(1.0));
    assert!(ask(&facts, 305, INSIDE).is_err());
    let changed = facts.with_scenario(conflicting);
    assert!(matches!(
        ask(&changed, 39, INSIDE),
        Err(UnknownReason::Unsettled(_))
    ));
    for arg in [
        "injured.14=2",
        "diseased.0=0",
        "procedure.14=55",
        "procedure.14=-2",
        "load.14=4",
        "load.14=NaN,10",
        "load.14=3,inf",
        "clothing.14=101",
        "clothing.14=-1",
    ] {
        assert!(scenario::console_scenario(&[arg]).is_err(), "{arg}");
    }
    for arg in [
        "injured.14=0",
        "diseased.14=1",
        "procedure.14=0",
        "load.14=1,2",
        "clothing.14=0",
    ] {
        assert!(scenario::console_scenario(&[arg, arg]).is_err());
    }
}

#[test]
fn quest_observations_are_independent_and_scoped_by_quest_and_stage() {
    let sources = sources();
    let observed = scenario::console_scenario(&[
        "stage.abc=30",
        "done.abc.30=1",
        "done.abc.10=0",
        "running.abc=0",
        "done.def.0=0",
        "stage.def=0",
        "running.def=1",
        "stage.123=0",
        "done.123.0=1",
    ])
    .unwrap()
    .unwrap();
    let facts = EngineFacts::new(&sources.connection, None, None).with_scenario(observed);
    let ask = |id, quest, stage| {
        let mut test = item(id);
        test.parameters[0].form = Some(FormId(quest));
        test.parameters[1].raw = Some(stage);
        condition_rules::Facts::function(
            &Functions(&facts),
            Call {
                item: &test,
                scope: Scope::default(),
            },
        )
    };
    assert_eq!(ask(58, 0xabc, 0), Ok(30.0));
    assert_eq!(ask(59, 0xabc, 30), Ok(1.0));
    assert_eq!(ask(59, 0xabc, 10), Ok(0.0));
    assert_eq!(ask(56, 0xabc, 0), Ok(0.0));
    assert_eq!(ask(56, 0xdef, 0), Ok(1.0));
    assert_eq!(ask(59, 0xdef, 0), Ok(0.0));
    assert_eq!(ask(59, 0x123, 0), Ok(1.0));
    assert!(ask(59, 0xabc, 20).is_err());
    assert!(ask(58, 0x777, 0).is_err());
}

#[test]
fn invalid_duplicate_or_inconsistent_quest_observations_fail() {
    for arg in [
        "stage.0=1",
        "stage.1=65536",
        "done.1.-1=0",
        "done.1.65536=1",
        "done.1.2=3",
        "running.1=true",
    ] {
        assert!(scenario::console_scenario(&[arg]).is_err(), "{arg}");
    }
    for args in [
        ["stage.a=2", "stage.0A=2"],
        ["done.a.3=0", "done.A.03=1"],
        ["running.a=0", "running.A=0"],
        ["stage.a=4", "done.a.4=0"],
        ["done.a.5=1", "stage.a=4"],
    ] {
        assert!(scenario::console_scenario(&args).is_err(), "{args:?}");
    }
}

#[test]
fn scenario_measurements_override_only_the_requested_field_and_reference() {
    let sources = sources();
    let state = scenario::console_scenario(&[
        "range.200.201=31.25",
        "av.200.Health=17.5",
        "inventory.200.170=3,1",
        "equipped.200.170=1",
        "inventory.200.f=0,0",
        "equipped.201.170=0",
    ])
    .unwrap()
    .unwrap();
    let a = FormId(INSIDE);
    let b = FormId(OUTSIDE);
    let armor = FormId(0x170);
    let base = EngineFacts::new(&sources.connection, None, None);
    let facts = EngineFacts::new(&sources.connection, None, None).with_scenario(state);
    assert_eq!(facts.distance(a, b), Some(31.25));
    assert_eq!(facts.distance(b, a), base.distance(b, a));
    assert_eq!(facts.actor_value(a, 24), Some(17.5));
    assert_eq!(facts.base_actor_value(a, 24), base.base_actor_value(a, 24));
    assert_eq!(facts.actor_value(b, 24), base.actor_value(b, 24));
    assert_eq!(
        facts.item_count(a, armor),
        Some(ItemCount {
            carried: 3,
            worn: 1
        })
    );
    assert_eq!(facts.item_count(a, FormId(15)), Some(ItemCount::default()));
    assert_eq!(facts.item_count(b, armor), base.item_count(b, armor));
    assert_eq!(facts.is_equipped(a, armor), Some(true));
    assert_eq!(facts.is_equipped(b, armor), Some(false));
}

#[test]
fn malformed_or_repeated_measurements_fail() {
    for bad in [
        "range.1.2=-1",
        "range.1.2=inf",
        "range.0.1=2",
        "av.1.Unknown=1",
        "av.1.Health=NaN",
        "inventory.1.2=0",
        "inventory.1.2=1,-1",
        "inventory.1.2=4294967296,0",
        "equipped.1.2=2",
        "intimidatable.1=3",
    ] {
        assert!(scenario::console_scenario(&[bad]).is_err(), "{bad}");
    }
    for arg in [
        "range.1.2=0",
        "av.1.Health=1",
        "inventory.1.2=0,0",
        "equipped.1.2=0",
        "intimidatable.1=1",
    ] {
        assert!(scenario::console_scenario(&[arg, arg]).is_err(), "{arg}");
    }
    assert!(scenario::console_scenario(&["av.1.Health=1", "av.01.health=2"]).is_err());
}

#[test]
fn rank_and_place_queries_distinguish_missing_empty_and_filled_bindings() {
    let sources = sources();
    insert(&sources.connection, 0x543, "REFR", vec![]);
    let scenario = scenario::console_scenario(&[
        "alias.333.1=none",
        "alias.333.2=200",
        "location-alias.333.3=222",
        "location-alias.333.4=none",
    ])
    .unwrap()
    .unwrap();
    let facts = EngineFacts::new(&sources.connection, None, None).with_scenario(scenario);
    let scope = Scope {
        quest: Some(FormId(0x333)),
        subject: Some(FormId(INSIDE)),
        ..Scope::default()
    };
    let ask = |test: &ConditionItem| {
        evaluate(std::slice::from_ref(test), scope, &Functions(&facts)).strict()
    };
    let mut rank = item(73);
    rank.comparison = Comparison::Value(-1.0);
    rank.run_on = RunOn::QuestAlias;
    rank.run_on_argument = 1;
    assert!(ask(&rank).is_err());
    rank.parameters[0].form = Some(FormId(GUARDS));
    assert!(ask(&rank).unwrap());
    rank.run_on_argument = 9;
    assert!(ask(&rank).is_err());
    rank.run_on = RunOn::Reference;
    rank.reference = Some(FormId(0x543));
    assert!(ask(&rank).unwrap());
    let mut cell = item(32);
    cell.flags = Flags::USE_ALIASES;
    cell.parameters[0].raw = Some(1);
    assert!(ask(&cell).unwrap());
    cell.run_on = RunOn::QuestAlias;
    cell.run_on_argument = 1;
    assert!(ask(&cell).is_err());
    cell.parameters[0].raw = Some(2);
    assert!(ask(&cell).unwrap());
    let mut location = item(360);
    location.run_on = RunOn::QuestAlias;
    location.run_on_argument = 1;
    location.parameters[0].raw = Some(3);
    assert!(ask(&location).unwrap());
    location.parameters[0].raw = Some(4);
    assert!(ask(&location).is_err());
}

#[test]
fn observed_subjects_keep_runtime_identity_and_placement_separate() {
    let sources = sources();
    let actor = FormId(0xff000001);
    let player = FormId(PLAYER_REFERENCE);
    let mut live = RuntimeConditions::default();
    let c = live.inputs_mut().activity_mut();
    c.current_locations.insert(actor, Some(FormId(HOLD)));
    c.editor_locations.insert(actor, Some(FormId(TOWN)));
    c.reference_types.insert((actor, FormId(KEYWORD)), true);
    c.resolved_bases.insert(actor, FormId(WOMAN));
    c.actor_sexes.insert(actor, Sex::Male);
    let original = live.clone();
    let scenario = scenario::console_scenario(&[
        "alias.120.1=FF000001",
        "actor-sex.FF000001=1",
        "resolved-base.FF000001=111",
        "current-location.200=none",
        "editor-location.14=none",
        "ref-type.14.106=0",
        "ref-type.FF000001.106=1",
    ])
    .unwrap()
    .unwrap();
    let facts = EngineFacts::new(&sources.connection, None, None)
        .with_providers(&live)
        .with_scenario(scenario);
    assert_eq!(facts.base_record(actor), Some(FormId(COPY)));
    assert_eq!(facts.authored_base(actor), None);
    assert_eq!(facts.sex(actor), Some(Sex::Female));
    assert_eq!(facts.location(actor), Some(Some(FormId(HOLD))));
    assert_eq!(facts.is_in_location(actor, FormId(TOWN)), Some(false));
    assert_eq!(facts.is_placed_in_location(actor, FormId(HOLD)), Some(true));
    assert_eq!(facts.location(FormId(INSIDE)), Some(None));
    assert_eq!(
        facts.placed_location(FormId(INSIDE)),
        Some(Some(FormId(TOWN)))
    );
    assert_eq!(facts.placed_location(player), Some(None));
    assert_eq!(facts.has_reference_type(actor, FormId(KEYWORD)), Some(true));
    assert_eq!(facts.has_reference_type(actor, FormId(TOWN)), Some(true));
    assert_eq!(facts.has_reference_type(player, FormId(TOWN)), Some(false));
    assert_eq!(facts.has_reference_type(player, FormId(HOLD)), None);
    let mut test = item(72);
    test.run_on = RunOn::QuestAlias;
    test.run_on_argument = 1;
    test.parameters[0].form = Some(FormId(COPY));
    test.comparison = Comparison::Value(1.0);
    let scope = Scope {
        quest: Some(FormId(QUEST)),
        ..Scope::default()
    };
    assert!(
        evaluate(&[test], scope, &Functions(&facts))
            .strict()
            .unwrap()
    );
    live.inputs_mut().remove_reference(actor);
    let changed = EngineFacts::new(&sources.connection, None, None).with_providers(&live);
    assert_eq!(changed.base_record(actor), None);
    assert_eq!(changed.sex(actor), None);
    assert_eq!(changed.location(actor), None);
    assert_eq!(changed.placed_location(actor), None);
    assert_eq!(changed.has_reference_type(actor, FormId(KEYWORD)), None);
    let old = EngineFacts::new(&sources.connection, None, None).with_providers(&original);
    assert_eq!(old.base_record(actor), Some(FormId(WOMAN)));
    assert_eq!(old.sex(actor), Some(Sex::Male));
    for bad in [
        "actor-sex.200=2",
        "resolved-base.200=0",
        "ref-type.14.0=1",
        "current-location.0=none",
        "editor-location.14=0",
    ] {
        assert!(scenario::console_scenario(&[bad]).is_err());
    }
}

#[test]
fn measured_ranges_and_faction_ranks_follow_their_snapshot_and_pair() {
    let sources = sources();
    let mut live = RuntimeConditions::default();
    let a = FormId(INSIDE);
    let b = FormId(OUTSIDE);
    let faction = FormId(TRADERS);
    let c = live.inputs_mut().activity_mut();
    c.distances.insert((a, b), f32::MAX);
    c.distances.insert((b, a), 0.0);
    c.faction_ranks.insert((a, faction), 0);
    c.faction_ranks.insert((b, faction), 4);
    let first = live.clone();
    let scenario = scenario::console_scenario(&[
        "range.201.200=12",
        "faction-rank.201.131=-1",
        "member.201.131=1",
    ])
    .unwrap()
    .unwrap();
    let facts = EngineFacts::new(&sources.connection, None, None)
        .with_providers(&live)
        .with_scenario(scenario);
    assert_eq!(facts.distance(a, b), Some(f32::MAX));
    assert_eq!(facts.distance(b, a), Some(12.0));
    assert_eq!(facts.faction_rank(a, faction), Some(Some(0)));
    assert_eq!(facts.faction_rank(b, faction), Some(Some(-1)));
    assert_eq!(facts.observed_membership(b, faction), Some(true));
    live.inputs_mut().remove_reference(a);
    let c = live.inputs_mut().activity_mut();
    assert!(c.distances.is_empty());
    assert_eq!(c.faction_ranks.len(), 1);
    c.distances.insert((a, b), f32::INFINITY);
    let changed = EngineFacts::new(&sources.connection, None, None).with_providers(&live);
    assert_eq!(changed.distance(a, b), None);
    let old = EngineFacts::new(&sources.connection, None, None).with_providers(&first);
    assert_eq!(old.distance(b, a), Some(0.0));
    assert_eq!(old.faction_rank(b, faction), Some(Some(4)));
    for bad in [
        "faction-rank.201.131=128",
        "faction-rank.0.131=1",
        "faction-rank.201.131=-129",
    ] {
        assert!(scenario::console_scenario(&[bad]).is_err());
    }
}

#[test]
fn membership_readings_do_not_replace_ranks_or_other_pairs() {
    use condition_rules::Facts;
    let sources = sources();
    let scenario = scenario::console_scenario(&["member.201.131=0", "member.200.131=1"])
        .unwrap()
        .unwrap();
    let facts = EngineFacts::new(&sources.connection, None, None).with_scenario(scenario);
    let ask = |actor, faction| {
        let mut test = item(71);
        test.parameters[0].form = Some(FormId(faction));
        test.parameters[0].raw = Some(faction);
        Functions(&facts).function(Call {
            item: &test,
            scope: Scope {
                subject: Some(FormId(actor)),
                ..Scope::default()
            },
        })
    };
    assert_eq!(ask(OUTSIDE, TRADERS), Ok(0.0));
    assert_eq!(ask(INSIDE, TRADERS), Ok(1.0));
    assert_eq!(ask(OUTSIDE, GUARDS), Ok(1.0));
    assert_eq!(
        facts.faction_rank(FormId(OUTSIDE), FormId(TRADERS)),
        Some(Some(-1))
    );
    for bad in ["member.201.0=1", "member.0.131=0", "member.201.131=2"] {
        assert!(scenario::console_scenario(&[bad]).is_err());
    }
    assert!(scenario::console_scenario(&["member.201.131=0", "member.201.131=1"]).is_err());
}

#[test]
fn observed_actor_state_is_local_and_separates_modified_values() {
    let sources = sources();
    let mut state = scenario::console_scenario(&[
        "dead.14=1",
        "dead.200=0",
        "base-av.200.Health=80",
        "av.200.Health=35",
    ])
    .unwrap()
    .unwrap();
    let a = FormId(INSIDE);
    let b = FormId(OUTSIDE);
    state.inputs.activity_mut().opponents.insert(a, b);
    let baseline = EngineFacts::new(&sources.connection, None, None);
    let facts = EngineFacts::new(&sources.connection, None, None).with_scenario(state);
    assert_eq!(facts.is_dead(FormId(PLAYER_REFERENCE)), Some(true));
    assert_eq!(facts.is_dead(a), Some(false));
    assert_eq!(facts.is_dead(b), baseline.is_dead(b));
    assert_eq!(facts.base_actor_value(a, 24), Some(80.0));
    assert_eq!(facts.actor_value(a, 24), Some(35.0));
    assert_eq!(
        facts.base_actor_value(b, 24),
        baseline.base_actor_value(b, 24)
    );
    assert_eq!(facts.activity(a, Activity::InCombat), Some(1.0));
    assert_eq!(
        facts.activity(b, Activity::InCombat),
        baseline.activity(b, Activity::InCombat)
    );
    for bad in [
        "dead.200=2",
        "dead.0=0",
        "base-av.200.Health=NaN",
        "base-av.200.Unknown=1",
    ] {
        assert!(scenario::console_scenario(&[bad]).is_err());
    }
    for key in ["dead.200=0", "base-av.200.Health=80"] {
        assert!(scenario::console_scenario(&[key, key]).is_err());
    }
}

#[test]
fn explicit_loaded_flags_and_relation_codes_are_scoped() {
    let sources = sources();
    let state = scenario::console_scenario(&[
        "loaded.14=1",
        "loaded.200=0",
        "relation.200.201=0",
        "relation.201.200=1",
        "relation.14.200=2",
        "relation.200.14=3",
    ])
    .unwrap()
    .unwrap();
    let a = FormId(INSIDE);
    let b = FormId(OUTSIDE);
    let player = FormId(PLAYER_REFERENCE);
    for (from, to, expected) in [
        (a, b, Relation::Neutral),
        (b, a, Relation::Enemy),
        (player, a, Relation::Ally),
        (a, player, Relation::Friend),
    ] {
        let pair = &state.pairs[&(from, to)];
        assert_eq!(pair.relation, Some(expected));
        assert_eq!(pair.hostile, None);
    }
    let facts = EngineFacts::new(&sources.connection, None, None).with_scenario(state);
    assert_eq!(facts.loaded_3d(player), Some(true));
    assert_eq!(facts.loaded_3d(a), Some(false));
    assert_eq!(facts.loaded_3d(b), None);
    for arg in [
        "loaded.0=1",
        "loaded.200=2",
        "relation.200.201=4",
        "relation.0.1=1",
        "relation.1.2=-1",
    ] {
        assert!(scenario::console_scenario(&[arg]).is_err(), "{arg}");
    }
    for arg in ["loaded.14=0", "relation.1.2=0"] {
        assert!(scenario::console_scenario(&[arg, arg]).is_err());
    }
}

#[test]
fn typed_scenarios_supply_each_activity_and_slot_with_its_own_parameters() {
    use condition_rules::Facts;
    let sources = sources();
    let scenario = scenario::console_scenario(&[
        "sight.200.201=1",
        "used-type.200=4",
        "cleared.201=0",
        "within.200.333.75=1",
        "dangerous-water.200=0",
        "last-mount=200",
        "emotion.200=3",
        "emotion-value.200=55.5",
        "velocity.200.Z=-3",
        "graph-float.200.Rate=0.25",
        "protected.200=1",
        "camera=201",
        "visible.201.right=1",
        "visible.201.left=0",
        "spell.200.right=2,4",
        "ward.200=2",
        "entry.200.65536=1",
        "target-offset.200.Z=-45",
        "target-speed.200=99",
        "target-angle.200.Z=15",
        "container.200=201",
        "location-loaded.201=1",
        "instant-exit.200=1",
        "friend-state.200=0",
        "bump-direction.200=-1",
        "graph-bool.200.Injured=1",
        "crash-land.200=0",
        "hasty-land.200=1",
        "bribe-success.200=1",
        "arresting.200=0",
        "graph-int.200.Index=-3",
        "shout-variation.200=2",
        "shout-variation.201=-1",
        "activator-height.200=63.5",
        "current-speed.200=54",
        "current-angle.200.Z=-22",
        "quick-exit.200=0",
        "knocked-state.200=4",
        "patrol-queued.200=1",
        "fast-travel.200=0",
    ])
    .unwrap()
    .unwrap();
    let facts = EngineFacts::new(&sources.connection, None, None).with_scenario(scenario);
    let ask = |id, who, raw, package| {
        let mut test = item(id);
        test.parameters[0].raw = Some(raw);
        if matches!(id, 27 | 624 | 250 | 625) {
            test.parameters[0].form = Some(FormId(OUTSIDE));
        }
        if matches!(id, 447 | 675) {
            test.parameters[0].text = Some(if id == 447 { "Rate" } else { "Index" }.into());
        }
        Functions(&facts).function(Call {
            item: &test,
            scope: Scope {
                subject: Some(FormId(who)),
                package: Some(FormId(package)),
                ..Scope::default()
            },
        })
    };
    let cases = [
        (27, 0, 1.0),
        (247, 4, 1.0),
        (250, 0, 0.0),
        (325, 75, 1.0),
        (332, 0, 0.0),
        (339, 0, 1.0),
        (434, 0, 3.0),
        (435, 0, 55.5),
        (446, 90, -3.0),
        (447, 0, 0.25),
        (476, 0, 1.0),
        (522, 0, 1.0),
        (523, 0, 0.0),
        (571, 1, 2.0),
        (572, 1, 4.0),
        (602, 2, 1.0),
        (614, 65536, 1.0),
        (620, 90, -45.0),
        (621, 0, 99.0),
        (622, 90, 15.0),
        (624, 0, 1.0),
        (625, 0, 1.0),
        (637, 0, 1.0),
        (638, 0, 0.0),
        (642, 0, -1.0),
        (645, 0, 1.0),
        (646, 0, 0.0),
        (647, 0, 1.0),
        (654, 0, 1.0),
        (657, 0, 0.0),
        (675, 0, -3.0),
        (676, 0, 2.0),
        (680, 0, 63.5),
        (683, 0, 54.0),
        (684, 90, -22.0),
        (703, 0, 0.0),
        (725, 0, 4.0),
        (732, 0, 1.0),
        (733, 0, 0.0),
    ];
    assert_eq!(cases.len(), 39);
    for (id, raw, expected) in cases {
        assert_eq!(ask(id, INSIDE, raw, 0x333), Ok(expected), "function {id}");
    }
    assert_eq!(ask(676, OUTSIDE, 0, 0x333), Ok(-1.0));
    assert!(ask(676, PLAYER_REFERENCE, 0, 0x333).is_err());
    assert_eq!(ask(602, INSIDE, 1, 0x333), Ok(0.0));
    assert_eq!(ask(247, INSIDE, 17, 0x333), Ok(0.0));
    assert_eq!(ask(339, OUTSIDE, 0, 0x333), Ok(0.0));
    assert!(ask(325, INSIDE, 75, 0x334).is_err());
    for (id, raw) in [
        (620, 88),
        (620, 2),
        (571, 0),
        (572, 2),
        (614, 131072),
        (325, 14),
    ] {
        assert!(ask(id, INSIDE, raw, 0x333).is_err(), "{id}");
    }
    for id in [27, 332, 434, 624, 675, 683] {
        assert!(ask(id, OUTSIDE, 0, 0x333).is_err(), "{id}");
    }
    assert_eq!(ask(9999, INSIDE, 0, 0x333), Err(UnknownReason::Function));
}

#[test]
fn a_scenario_hides_only_the_live_readings_that_it_replaces() {
    use condition_rules::Facts;
    let sources = sources();
    let [a, b] = [INSIDE, OUTSIDE].map(FormId);
    let mut runtime = RuntimeConditions::default();
    let live = runtime.inputs_mut().activity_mut();
    live.camera_target = Some(b);
    live.last_mount = Some(Some(a));
    live.events.insert(2, b);
    live.visible.insert(a, [Some(true), None]);
    live.visible.insert(b, [Some(false), Some(true)]);
    let actor = live.references.entry(a).or_default();
    actor.current_speed = Some(5.0);
    actor.velocity = [Some(1.0), Some(2.0), None];
    let ask = |args: &[&str], id, raw| {
        let scenario = scenario::console_scenario(args).unwrap().unwrap();
        let facts = EngineFacts::new(&sources.connection, None, None)
            .with_providers(&runtime)
            .with_scenario(scenario);
        let mut test = item(id);
        test.parameters[0].raw = Some(raw);
        let subject = Some(a);
        Functions(&facts).function(Call {
            item: &test,
            scope: Scope {
                subject,
                ..Scope::default()
            },
        })
    };
    let other = ["protected.200=1", "velocity.200.X=9"];
    assert_eq!(ask(&other, 683, 0), Ok(5.0));
    assert_eq!(ask(&other, 446, 88), Ok(9.0));
    assert_eq!(ask(&other, 446, 89), Ok(2.0));
    assert_eq!(ask(&other, 339, 0), Ok(1.0));
    assert_eq!(ask(&["last-mount=none"], 339, 0), Ok(0.0));
    // The camera of the scenario goes before the live one.
    assert_eq!(ask(&other, 522, 0), Ok(0.0));
    assert_eq!(ask(&["camera=200"], 522, 0), Ok(1.0));
}

#[test]
fn captured_activity_is_immutable_and_forgets_incoming_links_on_removal() {
    let sources = sources();
    let mut world = World::new();
    let mut runtime = RuntimeConditions::default();
    let a = FormId(INSIDE);
    let b = FormId(OUTSIDE);
    let activity = runtime.inputs_mut().activity_mut();
    activity.sight.insert((a, b), false);
    let actor = activity.references.entry(a).or_default();
    actor.container = Some(Some(b));
    actor.current_speed = Some(5.0);
    world.insert_resource(runtime);
    let first = Moment::now(&mut world);
    {
        let mut live = world.resource_mut::<RuntimeConditions>();
        live.inputs_mut().remove_reference(b);
        live.register(683, |_| Ok(9.0)).unwrap();
    }
    let next = Moment::now(&mut world);
    for (id, value) in [(27, 0.0), (624, 1.0)] {
        let mut test = item(id);
        test.parameters[0].form = Some(b);
        assert_eq!(read_input(&sources, &first, Some(a), &test), Ok(value));
        assert!(read_input(&sources, &next, Some(a), &test).is_err());
    }
    assert_eq!(read_input(&sources, &first, Some(a), &item(683)), Ok(5.0));
    assert_eq!(read_input(&sources, &next, Some(a), &item(683)), Ok(9.0));
    assert_eq!(
        read_input(&sources, &first, None, &item(683)),
        Err(UnknownReason::NoSubject)
    );
}

#[test]
fn activity_parser_rejects_ambiguous_keys_invalid_slots_and_nonfinite_values() {
    for arg in [
        "velocity.200.A=1",
        "target-angle.200.Z=inf",
        "current-speed.200=-1",
        "last-mount=0",
        "within.200.0.1=1",
        "sight.200.201=2",
        "visible.201.up=1",
        "container.200=0",
        "spell.200.left=1,5",
        "spell.200.left=3,1",
        "spell.200.none=1,2",
        "graph-float.200.Speed=NaN",
        "graph-bool.200.Injured=2",
        "entry.200.foo=1",
        "emotion.200=-1",
        "replaced.200.voice=1",
        "replaced.200.right=0.5",
        "shout-variation.200=-2",
        "shout-variation.200=65536",
        "unknown.200=1",
    ] {
        assert!(scenario::console_scenario(&[arg]).is_err(), "{arg}");
    }
    for arg in [
        "replaced.200.left=-1",
        "container.200=none",
        "last-mount=none",
        "target-offset.200.Z=0",
        "sight.200.201=0",
        "spell.200.left=0,1",
        "graph-int.200.Index=-1",
        "visible.201.left=0",
        "within.200.333.0=1",
    ] {
        assert!(scenario::console_scenario(&[arg]).is_ok(), "{arg}");
        assert!(scenario::console_scenario(&[arg, arg]).is_err(), "{arg}");
    }
    assert!(scenario::console_scenario(&["graph-int.200.X=1", "graph-bool.200.X=0"]).is_err());
}

#[test]
fn changed_quest_activity_does_not_reuse_initial_aliases() {
    let db = pack_with_quests();
    let scenario =
        scenario::console_scenario(&["running.140=0", "running.141=1", "alias.140.2=201"])
            .unwrap()
            .unwrap();
    let facts = EngineFacts::new(&db, None, None).with_scenario(scenario);
    assert_eq!(facts.alias_reference(FormId(WAITING), 0), None);
    assert_eq!(facts.alias_reference(FormId(RUNNING), 0), None);
    assert_eq!(facts.alias_location(FormId(RUNNING), 4), None);
    assert_eq!(
        facts.alias_reference(FormId(RUNNING), 2),
        Some(Some(FormId(OUTSIDE)))
    );
}

#[test]
fn package_reference_and_null_checks_share_the_actors_input() {
    let sources = sources();
    let a = FormId(INSIDE);
    let b = FormId(OUTSIDE);
    let p = FormId(0x444);
    let mut live = RuntimeConditions::default();
    let c = live.inputs_mut().activity_mut();
    c.actor_package_refs.insert((a, p, 1), Some(b));
    c.actor_package_refs.insert((b, p, 1), Some(a));
    c.package_refs.insert((p, 1), Some(p));
    let scenario =
        scenario::console_scenario(&["package-ref.200.444.1=none", "package-ref.200.444.2=201"])
            .unwrap()
            .unwrap();
    let facts = EngineFacts::new(&sources.connection, None, None)
        .with_providers(&live)
        .with_scenario(scenario);
    let scope = |subject| Scope {
        subject,
        package: Some(p),
        ..Scope::default()
    };
    let mut test = item(72);
    test.run_on = RunOn::PackageData;
    test.run_on_argument = 1;
    for (actor, expected) in [(Some(a), None), (Some(b), Some(a)), (None, Some(p))] {
        let scope = scope(actor);
        assert_eq!(facts.run_on(Call { item: &test, scope }), Ok(expected));
        assert_eq!(facts.null_package_data(scope, 1), Some(expected.is_none()));
    }
    assert_eq!(facts.package_reference(scope(Some(a)), 2), Some(Some(b)));
    assert_eq!(facts.package_reference(scope(Some(b)), 2), None);
    assert_eq!(facts.null_package_data(scope(None), 2), None);
    assert!(
        scenario::console_scenario(&["package-ref.200.444.1=none", "package-ref.200.444.1=201"])
            .is_err()
    );
    live.inputs_mut().remove_reference(a);
    let c = live.inputs_mut().activity_mut();
    assert!(c.actor_package_refs.is_empty());
    assert_eq!(c.package_refs.get(&(p, 1)), Some(&Some(p)));
}

#[test]
fn empty_run_on_matches_still_use_the_comparison_and_require_a_known_slot() {
    let sources = sources();
    let mut live = RuntimeConditions::default();
    let c = live.inputs_mut().activity_mut();
    let actor = FormId(INSIDE);
    let other = FormId(OUTSIDE);
    c.opponents.insert(actor, other);
    c.links.insert((actor, None), Some(other));
    c.links.insert((actor, Some(other)), Some(other));
    let scenario = scenario::console_scenario(&[
        "combat.200=none",
        "alias.333.1=none",
        "alias.333.2=201",
        "package-ref.444.1=none",
        "link.200=none",
    ])
    .unwrap()
    .unwrap();
    let facts = EngineFacts::new(&sources.connection, None, None)
        .with_providers(&live)
        .with_scenario(scenario);
    assert_eq!(
        facts.linked_reference(actor, Some(other)),
        Some(Some(other))
    );
    let scope = Scope {
        subject: Some(actor),
        quest: Some(FormId(0x333)),
        package: Some(FormId(0x444)),
        ..Scope::default()
    };
    let ask = |test: &ConditionItem, scope| {
        evaluate(std::slice::from_ref(test), scope, &Functions(&facts)).strict()
    };
    for run_on in [
        RunOn::CombatTarget,
        RunOn::LinkedReference,
        RunOn::QuestAlias,
        RunOn::PackageData,
    ] {
        for id in [67, 69, 71, 72, 136, 359, 560] {
            let mut test = item(id);
            test.run_on = run_on;
            test.run_on_argument = 1;
            assert!(ask(&test, scope).is_err());
            test.parameters[0].form = Some(other);
            assert!(ask(&test, scope).unwrap());
            test.comparison = Comparison::Value(1.0);
            assert!(!ask(&test, scope).unwrap());
            test.run_on_argument = 9;
            if run_on != RunOn::LinkedReference {
                assert!(
                    ask(
                        &test,
                        Scope {
                            subject: Some(other),
                            ..scope
                        }
                    )
                    .is_err()
                );
            }
            test.run_on = RunOn::Subject;
            assert!(ask(&test, Scope::default()).is_err());
        }
    }
    let mut sex = item(70);
    sex.run_on = RunOn::CombatTarget;
    for value in [0, 1] {
        sex.parameters[0].raw = Some(value);
        assert!(ask(&sex, scope).unwrap());
    }
    sex.parameters[0].raw = Some(2);
    assert!(ask(&sex, scope).is_err());
    let mut alias = item(566);
    alias.run_on = RunOn::CombatTarget;
    alias.parameters[0].raw = Some(1);
    assert!(ask(&alias, scope).is_err());
    alias.parameters[0].raw = Some(2);
    assert!(ask(&alias, scope).unwrap());
    alias.parameters[0].raw = Some(3);
    assert!(ask(&alias, scope).is_err());
    let mut distance = item(1);
    distance.run_on = RunOn::CombatTarget;
    distance.parameters[0].form = Some(other);
    assert!(ask(&distance, scope).is_err());
    let mut test = item(136);
    test.run_on = RunOn::CombatTarget;
    test.flags = Flags::USE_ALIASES;
    test.parameters[0].raw = Some(1);
    assert!(ask(&test, scope).is_err());
    for pair in [
        ["combat.200=201", "combat.200=none"],
        ["combat.200=none", "combat.200=201"],
        ["link.200=201", "link.200=none"],
    ] {
        assert!(scenario::console_scenario(&pair).is_err());
    }
}

#[test]
fn a_quest_keeps_its_triggering_event_across_target_and_event_changes() {
    let sources = sources();
    let mut live = RuntimeConditions::default();
    let actor = FormId(INSIDE);
    let other = FormId(OUTSIDE);
    let quest = FormId(QUEST);
    let c = live.inputs_mut().activity_mut();
    c.set_opponent(actor, Some(other));
    c.events.insert(-1, actor);
    c.events.insert(7, other);
    c.events.insert(8, other);
    c.story.insert((None, 8), StoryMember::Number(0.0));
    c.retain_story_event(quest);
    let first = live.clone();
    let c = live.inputs_mut().activity_mut();
    c.set_opponent(actor, None);
    c.replace_story_event(None, HashMap::from([(9, StoryMember::Form(actor))]));
    let facts = EngineFacts::new(&sources.connection, None, None).with_providers(&live);
    assert_eq!(facts.opponent(actor), Some(None));
    assert_eq!(facts.story_member(None, 7), None);
    assert_eq!(
        facts.story_member(Some(quest), 7),
        Some(StoryMember::Reference(other))
    );
    assert_eq!(
        facts.story_member(Some(quest), 8),
        Some(StoryMember::Number(0.0))
    );
    assert_eq!(facts.story_member(Some(quest), -1), None);
    let old = EngineFacts::new(&sources.connection, None, None).with_providers(&first);
    assert_eq!(old.opponent(actor), Some(Some(other)));
    assert_eq!(
        old.story_member(None, -1),
        Some(StoryMember::Reference(actor))
    );
    let c = live.inputs_mut().activity_mut();
    c.retain_story_event(quest);
    c.set_opponent(actor, Some(other));
    c.links.insert((actor, None), Some(other));
    let facts = EngineFacts::new(&sources.connection, None, None).with_providers(&live);
    assert_eq!(facts.opponent(actor), Some(Some(other)));
    assert_eq!(facts.story_member(Some(quest), 7), None);
    assert_eq!(
        facts.story_member(Some(quest), 9),
        Some(StoryMember::Form(actor))
    );
    live.inputs_mut().remove_reference(other);
    let facts = EngineFacts::new(&sources.connection, None, None).with_providers(&live);
    assert_eq!(facts.opponent(actor), None);
    assert_eq!(
        facts.binding(|c| c.links.get(&(actor, None)).copied()),
        None
    );
}

#[test]
fn event_members_survive_partial_scenarios_without_crossing_quest_boundaries() {
    let sources = sources();
    let mut live = RuntimeConditions::default();
    let context = live.inputs_mut().activity_mut();
    let quest = Some(FormId(QUEST));
    let actor = FormId(INSIDE);
    context
        .story
        .insert((quest, 1), StoryMember::Reference(actor));
    context.story.insert((quest, 2), StoryMember::Number(7.0));
    context
        .story
        .insert((quest, 3), StoryMember::Reference(actor));
    context.events.insert(4, actor);
    let scenario =
        scenario::console_scenario(&["alias.333.1=none", "story.120.3.number=0", "event.1=201"])
            .unwrap()
            .unwrap();
    let facts = EngineFacts::new(&sources.connection, None, None)
        .with_providers(&live)
        .with_scenario(scenario);
    let resolve = |quest, index| {
        let mut test = item(14);
        test.run_on = RunOn::EventData;
        test.run_on_argument = index;
        facts.run_on(Call {
            item: &test,
            scope: Scope {
                quest,
                ..Scope::default()
            },
        })
    };
    assert_eq!(resolve(quest, 1), Ok(Some(actor)));
    assert_eq!(resolve(None, 1), Ok(Some(FormId(OUTSIDE))));
    assert_eq!(resolve(None, 4), Ok(Some(actor)));
    assert!(resolve(quest, 4).is_err());
    assert!(resolve(quest, 3).is_err());
    assert!(resolve(Some(FormId(0x121)), 1).is_err());
    let mut test = item(576);
    test.parameters[0].raw = Some(2 | (2 << 16));
    let scope = Scope {
        quest,
        ..Scope::default()
    };
    assert_eq!(facts.scoped_event_data(scope, &test.parameters), Some(7.0));
    test.parameters[0].raw = Some(2 | (3 << 16));
    assert_eq!(facts.scoped_event_data(scope, &test.parameters), Some(0.0));
    test.parameters[0].raw = Some(4 << 16);
    test.parameters[1].form = Some(FormId(COPY));
    assert_eq!(
        facts.scoped_event_data(Scope::default(), &test.parameters),
        Some(1.0)
    );
    assert_eq!(facts.scoped_event_data(scope, &test.parameters), None);
}

#[test]
fn partial_scenarios_preserve_live_bindings_and_explicit_empty_slots() {
    let sources = sources();
    let mut live = RuntimeConditions::default();
    let context = live.inputs_mut().activity_mut();
    let a = FormId(INSIDE);
    let b = FormId(OUTSIDE);
    let quest = FormId(0x333);
    let package = FormId(0x444);
    context.opponents.insert(a, b);
    context.opponents.insert(b, a);
    for slot in [1_u16, 2] {
        context.aliases.insert((quest, slot), Some(a));
        context.location_aliases.insert((quest, slot), Some(b));
        context
            .package_refs
            .insert((package, u32::from(slot)), Some(a));
    }
    let scenario = scenario::console_scenario(&[
        "alias.333.2=none",
        "location-alias.333.2=none",
        "package-ref.444.2=none",
        "combat.201=14",
        "alias.334.1=none",
    ])
    .unwrap()
    .unwrap();
    let facts = EngineFacts::new(&sources.connection, None, None)
        .with_providers(&live)
        .with_scenario(scenario);
    let scope = Scope {
        subject: Some(a),
        quest: Some(quest),
        package: Some(package),
        ..Scope::default()
    };
    let resolve = |run_on, slot, subject| {
        let mut test = item(46);
        test.run_on = run_on;
        test.run_on_argument = slot;
        facts.run_on(Call {
            item: &test,
            scope: Scope { subject, ..scope },
        })
    };
    assert_eq!(resolve(RunOn::CombatTarget, 0, Some(a)), Ok(Some(b)));
    assert_eq!(
        resolve(RunOn::CombatTarget, 0, Some(b)),
        Ok(Some(FormId(PLAYER_REFERENCE)))
    );
    assert!(resolve(RunOn::CombatTarget, 0, None).is_err());
    assert_eq!(facts.activity(a, Activity::InCombat), Some(1.0));
    for source in [RunOn::QuestAlias, RunOn::PackageData] {
        assert_eq!(resolve(source, 1, Some(a)), Ok(Some(a)));
        assert_eq!(resolve(source, 2, Some(a)), Ok(None));
        assert!(resolve(source, 3, Some(a)).is_err());
    }
    assert_eq!(facts.alias_location(quest, 1), Some(Some(b)));
    assert_eq!(facts.alias_location(quest, 2), Some(None));
}

#[test]
fn reference_bindings_distinguish_empty_aliases_from_missing_inputs() {
    use condition_rules::Facts;
    let sources = sources();
    let scenario = scenario::console_scenario(&[
        "alias.333.1=201",
        "alias.333.2=none",
        "location-alias.333.1=222",
        "cleared.222=1",
        "package-ref.444.1=201",
        "sight.200.201=1",
        "container.200=none",
    ])
    .unwrap()
    .unwrap();
    let facts = EngineFacts::new(&sources.connection, None, None).with_scenario(scenario);
    let ask = |id, flags, raw| {
        let mut test = item(id);
        test.flags = flags;
        test.parameters[0].raw = Some(raw);
        Functions(&facts).function(Call {
            item: &test,
            scope: Scope {
                subject: Some(FormId(INSIDE)),
                quest: Some(FormId(0x333)),
                package: Some(FormId(0x444)),
                ..Scope::default()
            },
        })
    };
    assert_eq!(ask(27, Flags::USE_ALIASES, 1), Ok(1.0));
    assert_eq!(ask(27, Flags::USE_PACKAGE_DATA, 1), Ok(1.0));
    assert_eq!(ask(250, Flags::USE_ALIASES, 1), Ok(1.0));
    assert_eq!(ask(624, Flags::USE_ALIASES, 1), Ok(0.0));
    assert!(ask(624, Flags::USE_ALIASES, 2).is_err());
    assert!(ask(620, Flags::USE_ALIASES, 90).is_err());
    assert!(
        ask(
            27,
            Flags(Flags::USE_ALIASES.0 | Flags::USE_PACKAGE_DATA.0),
            1
        )
        .is_err()
    );
}

#[test]
fn sight_requires_an_actor_target_for_a_non_player_actor() {
    use condition_rules::Facts;
    let sources = sources();
    insert(&sources.connection, OUTSIDE, "ACHR", vec![]);
    let scenario = scenario::console_scenario(&[
        "alias.333.2=none",
        "package-ref.444.2=none",
        "sight.200.201=1",
    ])
    .unwrap()
    .unwrap();
    let facts = EngineFacts::new(&sources.connection, None, None).with_scenario(scenario);
    let ask = |subject: Option<u32>, flags, raw| {
        let mut test = item(27);
        test.flags = flags;
        test.parameters[0].raw = Some(raw);
        Functions(&facts).function(Call {
            item: &test,
            scope: Scope {
                subject: subject.map(FormId),
                quest: Some(FormId(0x333)),
                package: Some(FormId(0x444)),
                ..Scope::default()
            },
        })
    };
    for flags in [Flags::USE_ALIASES, Flags::USE_PACKAGE_DATA] {
        assert_eq!(ask(Some(OUTSIDE), flags, 2), Ok(0.0));
        assert!(ask(Some(OUTSIDE), flags, 3).is_err());
        assert!(ask(Some(PLAYER_REFERENCE), flags, 2).is_err());
        assert!(ask(None, flags, 2).is_err());
    }
}

#[test]
fn story_members_are_typed_and_retained_by_the_owning_quest() {
    use condition_rules::Facts;
    let sources = sources();
    insert(&sources.connection, 0x650, "KYWD", vec![]);
    insert(
        &sources.connection,
        0x651,
        "MISC",
        vec![(*b"KWDA", link(0x650))],
    );
    insert(
        &sources.connection,
        0x652,
        "FLST",
        vec![(*b"LNAM", link(0x651))],
    );
    let state = scenario::console_scenario(&[
        "story.120.12630.number=0",
        "story.121.12630.number=-3.5",
        "story.current.12630.number=8",
        "story.120.12623.form=651",
        "story.120.12614.ref=200",
    ])
    .unwrap()
    .unwrap();
    let facts = EngineFacts::new(&sources.connection, None, None).with_scenario(state);
    let quest = Some(FormId(QUEST));
    let ask = |owner, op: u16, member: u16, arg: Option<u32>| {
        let mut test = item(576);
        test.parameters[0].raw = Some(u32::from(op) | (u32::from(member) << 16));
        test.parameters[1].form = arg.map(FormId);
        Functions(&facts).function(Call {
            item: &test,
            scope: Scope {
                quest: owner,
                ..Scope::default()
            },
        })
    };
    assert_eq!(ask(quest, 2, 12630, None), Ok(0.0));
    assert_eq!(ask(None, 2, 12630, None), Ok(8.0));
    assert_eq!(ask(Some(FormId(0x121)), 2, 12630, None), Ok(-3.5));
    assert!(ask(Some(FormId(0x122)), 2, 12630, None).is_err());
    for (op, arg, v) in [
        (0, 0x651, 1.0),
        (0, 0x650, 0.0),
        (1, 0x652, 1.0),
        (3, 0x650, 1.0),
    ] {
        assert_eq!(ask(quest, op, 12623, Some(arg)), Ok(v));
    }
    assert_eq!(ask(quest, 0, 12614, Some(COPY)), Ok(1.0));
    assert!(ask(quest, 4, 12623, Some(0x650)).is_err());
    assert!(ask(quest, 1, 12623, Some(0x651)).is_err());
    assert!(ask(quest, 3, 12630, Some(0x650)).is_err());
    assert!(ask(quest, 2, 12623, None).is_err());
    let mut test = item(14);
    test.run_on = RunOn::EventData;
    test.run_on_argument = 12614;
    let scope = Scope {
        quest,
        ..Scope::default()
    };
    assert_eq!(
        facts.run_on(Call { item: &test, scope }),
        Ok(Some(FormId(INSIDE)))
    );
    test.run_on_argument = 12623;
    assert!(facts.run_on(Call { item: &test, scope }).is_err());
    for arg in [
        "story.120.1.form=0",
        "story.120.1.number=NaN",
        "story.120.65536.ref=2",
        "story.120.1.other=2",
    ] {
        assert!(scenario::console_scenario(&[arg]).is_err());
    }
    assert!(scenario::console_scenario(&["story.120.1.ref=2", "story.120.1.number=2"]).is_err());
}
