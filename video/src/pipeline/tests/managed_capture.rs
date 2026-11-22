use super::*;

fn replacement_pipeline() -> Pipeline {
    let settings: Settings = serde_json::from_value(json!({
        "enabled":true, "capture_providers":["dxgi"],
        "external_capture_providers":{"acme":"acme.capture/1"}
    }))
    .unwrap();
    settings.validate().unwrap();
    Pipeline::new(
        settings,
        "test".into(),
        Arc::new(Mutex::new(Queues::default())),
    )
}

fn replacement_request(provider: &str) -> Value {
    json!({"action":"open","operation_id":"managed-video","packet_boundaries":true,
        "encoder":encoder_identity(),"configuration":open_configuration(),"capture_binding":{
            "capture_provider":provider,"selector_schema":"acme.capture-selector/2",
            "selector":{"compositor_handle":[42,91]},
            "resource":{"provider":"example.display","resource_id":"desktop",
                "incarnation":"one","revision":7,"execution_domain":"seat","mutation_domain":null,
                "mutation_domains":[]},
            "mode":{"width":1920,"height":1080,"refresh_millihz":60000,"hdr":false},
            "plan_revision":11,"geometry_revision":5,"generation":3,"fallback":"forbidden",
        }
    })
}

fn replacement_observation() -> Value {
    json!({"width":1920,"height":1080,"refresh_millihz":60000,
        "native_identity":{"compositor":"example","object":9}})
}

#[test]
fn exact_binding_opens_observes_and_retires_the_selected_replacement() {
    let mut pipeline = replacement_pipeline();
    let observation = replacement_observation();
    let mut runtime = Runtime {
        capture_source_observation: Some(observation.clone()),
        ..Runtime::default()
    };
    let mut plane = FakePlane::default();
    let unknown = serde_json::from_value(replacement_request("other.capture/1")).unwrap();
    pipeline.handle("alice", 90, unknown, &mut |command| runtime.send(command));
    assert_eq!(
        runtime.completed[0].1["code"],
        "capture_provider_not_allowed"
    );
    assert_eq!(runtime.open_effects, 0);

    let selected = replacement_request("acme.capture/1");
    pipeline.handle(
        "alice",
        91,
        serde_json::from_value(selected.clone()).unwrap(),
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 16);
    assert_eq!(pipeline.streams[&1].stage, Stage::Running);
    let open = runtime
        .commands
        .iter()
        .find_map(|command| match command {
            Command::Request {
                service, payload, ..
            } if service == "acme.capture/1" && payload["action"] == "open" => Some(payload),
            _ => None,
        })
        .unwrap();
    assert_eq!(open["capture_binding"], selected["capture_binding"]);
    assert!(open.get("output").is_none());
    assert!(!runtime.commands.iter().any(|command| {
        matches!(command, Command::Request {service, ..} if service == CAPTURE)
    }));

    for (caller, request) in [("bob", 92), ("alice", 93)] {
        pipeline.handle(
            caller,
            request,
            Operation::ObserveCapture { stream: 1 },
            &mut |command| runtime.send(command),
        );
    }
    tick(&mut pipeline, &mut runtime, &mut plane, 5);
    assert!(runtime.completed.contains(&(92, error("not_found"))));
    assert!(runtime.completed.contains(&(
        93,
        json!({"ok":true,"stream":1,"observed_capture":observation})
    )));

    pipeline.handle(
        "alice",
        94,
        Operation::Close { stream: 1 },
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 10);
    assert!(runtime.commands.iter().any(|command| matches!(command,
        Command::Request {service, payload, ..}
            if service == "acme.capture/1" && payload["action"] == "close" && payload["stream"] == 41
    )));
}

#[test]
fn exact_binding_never_adopts_a_capture_reply_from_another_operation() {
    for stale_lookup in [false, true] {
        let mut pipeline = replacement_pipeline();
        let mut runtime = Runtime {
            capture_source_observation: Some(replacement_observation()),
            bound_capture_open_identity: Some((99, "previous-operation".into())),
            bound_capture_lookup_identity: stale_lookup.then(|| (99, "previous-operation".into())),
            ..Runtime::default()
        };
        let mut plane = FakePlane::default();
        pipeline.handle(
            "alice",
            90,
            serde_json::from_value(replacement_request("acme.capture/1")).unwrap(),
            &mut |command| runtime.send(command),
        );
        tick(&mut pipeline, &mut runtime, &mut plane, 30);
        let capture_closes: Vec<_> = runtime
            .commands
            .iter()
            .filter_map(|command| match command {
                Command::Request {
                    service, payload, ..
                } if service == "acme.capture/1" && payload["action"] == "close" => {
                    payload["stream"].as_u64()
                }
                _ => None,
            })
            .collect();
        assert!(!runtime.commands.iter().any(|command| matches!(command,
            Command::Request {service, payload, ..}
                if service == ENCODE && payload["action"] == "open"
        )));
        if stale_lookup {
            assert!(capture_closes.is_empty());
            assert!(pipeline.streams[&1].unresolved);
        } else {
            assert_eq!(capture_closes, [41]);
            assert!(pipeline.streams.is_empty());
        }
    }
}
