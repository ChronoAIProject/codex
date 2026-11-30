//! Verifies sampling retries before output and terminal errors after output
//! when a model stream closes before `response.completed`.

use codex_core::TurnInputRequest;
use codex_model_provider_info::ModelProviderInfo;
use codex_model_provider_info::WireApi;
use codex_protocol::protocol::EventMsg;
use codex_protocol::user_input::UserInput;
use core_test_support::responses;
use core_test_support::skip_if_no_network;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::start_streaming_sse_server;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use std::net::TcpListener;
use wiremock::MockServer;

fn sse_incomplete() -> String {
    responses::sse(vec![serde_json::json!({
        "type": "response.output_item.done",
    })])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retries_on_early_close() {
    skip_if_no_network!();

    let incomplete_sse = sse_incomplete();
    let completed_sse = responses::sse_completed("resp_ok");

    let (server, _) = start_streaming_sse_server(vec![
        vec![StreamingSseChunk {
            gate: None,
            body: incomplete_sse,
        }],
        vec![StreamingSseChunk {
            gate: None,
            body: completed_sse,
        }],
    ])
    .await;

    // Configure retry behavior explicitly to avoid mutating process-wide
    // environment variables.

    let model_provider = ModelProviderInfo {
        name: "openai".into(),
        base_url: Some(format!("{}/v1", server.uri())),
        model_catalog_url: None,
        // Environment variable that should exist in the test environment.
        // ModelClient will return an error if the environment variable for the
        // provider is not set.
        env_key: Some("PATH".into()),
        env_key_instructions: None,
        experimental_bearer_token: None,
        auth: None,
        gateway_oauth: None,
        aws: None,
        wire_api: WireApi::Responses,
        query_params: None,
        http_headers: None,
        env_http_headers: None,
        // exercise retry path: first attempt yields incomplete stream, so allow 1 retry
        request_max_retries: Some(0),
        stream_max_retries: Some(1),
        stream_idle_timeout_ms: Some(2000),
        websocket_connect_timeout_ms: None,
        requires_openai_auth: false,
        supports_websockets: false,
        supports_standalone_web_search: false,
        capabilities: None,
        include_internal_metadata: false,
    };

    let TestCodex { codex, .. } = test_codex()
        .with_config(move |config| {
            config.model_provider = model_provider;
        })
        .build_with_streaming_server(&server)
        .await
        .unwrap();

    codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "hello".into(),
            text_elements: Vec::new(),
        }]))
        .await
        .unwrap();

    // Wait until TurnComplete (should succeed after retry).
    wait_for_event(&codex, |event| matches!(event, EventMsg::TurnComplete(_))).await;

    let requests = server.requests().await;
    assert_eq!(
        requests.len(),
        2,
        "expected retry after incomplete SSE stream"
    );

    server.shutdown().await;
}

#[test_case::test_case(false; "after_text_delta")]
#[test_case::test_case(true; "after_completed_item")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_after_output_does_not_retry(item_completed: bool) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let mut interrupted = vec![
        responses::ev_response_created("resp_interrupted"),
        responses::ev_message_item_added("msg_partial", ""),
        responses::ev_output_text_delta("partial answer"),
    ];
    if item_completed {
        interrupted.push(responses::ev_assistant_message(
            "msg_partial",
            "partial answer",
        ));
    }
    let server = responses::start_mock_server().await;
    let requests = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(interrupted),
            responses::sse(vec![
                responses::ev_response_created("resp_next"),
                responses::ev_assistant_message("msg_next", "next answer"),
                responses::ev_completed("resp_next"),
            ]),
        ],
    )
    .await;
    let test = test_codex()
        .with_config(|config| {
            config.model_provider.supports_websockets = false;
            config.model_provider.request_max_retries = Some(0);
            config.model_provider.stream_max_retries = Some(1);
        })
        .build(&server)
        .await?;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "answer once".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let mut deltas = String::new();
    let mut errors = Vec::new();
    wait_for_event(&test.codex, |event| {
        match event {
            EventMsg::AgentMessageContentDelta(delta) => deltas.push_str(&delta.delta),
            EventMsg::Error(error) => errors.push(error.message.clone()),
            _ => {}
        }
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert_eq!(deltas, "partial answer");
    assert_eq!(
        errors,
        ["stream disconnected before completion: stream closed before response.completed"]
    );
    assert_eq!(requests.requests().len(), 1);

    test.submit_turn("answer a new prompt").await?;
    assert_eq!(requests.requests().len(), 2);
    Ok(())
}

#[test_case::test_case(false; "empty_start_can_retry")]
#[test_case::test_case(true; "raw_delta_preserves_failure")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_during_reasoning(release_delta: bool) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let mut interrupted = vec![
        responses::ev_response_created("resp_interrupted"),
        responses::ev_reasoning_item_added("reasoning", &[]),
    ];
    if release_delta {
        interrupted.push(responses::ev_reasoning_text_delta("reasoning content"));
    }
    let server = responses::start_mock_server().await;
    let mut attempts = vec![responses::sse(interrupted)];
    if !release_delta {
        attempts.push(responses::sse(vec![
            responses::ev_response_created("resp_next"),
            responses::ev_assistant_message("msg_next", "answer after retry"),
            responses::ev_completed("resp_next"),
        ]));
    }
    let requests = responses::mount_sse_sequence(&server, attempts).await;
    let test = test_codex()
        .with_config(|config| {
            config.model_provider.supports_websockets = false;
            config.model_provider.request_max_retries = Some(0);
            config.model_provider.stream_max_retries = Some(1);
        })
        .build(&server)
        .await?;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "answer once".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let mut reasoning = String::new();
    let terminal = wait_for_event(&test.codex, |event| {
        if let EventMsg::ReasoningRawContentDelta(delta) = event {
            reasoning.push_str(&delta.delta);
        }
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let EventMsg::TurnComplete(terminal) = terminal else {
        unreachable!("predicate guarantees a turn terminal");
    };
    if release_delta {
        assert_eq!(reasoning, "reasoning content");
        assert_eq!(
            terminal.error.as_ref().map(|error| error.message.as_str()),
            Some("stream disconnected before completion: stream closed before response.completed")
        );
        assert_eq!(requests.requests().len(), 1);
    } else {
        assert!(reasoning.is_empty());
        assert_eq!(terminal.error, None);
        assert_eq!(
            terminal.last_agent_message.as_deref(),
            Some("answer after retry")
        );
        assert_eq!(requests.requests().len(), 2);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn websocket_close_after_output_does_not_fall_back_to_http() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_websocket_server(vec![vec![
        vec![
            responses::ev_response_created("prewarm"),
            responses::ev_completed("prewarm"),
        ],
        vec![
            responses::ev_response_created("resp_interrupted"),
            responses::ev_message_item_added("msg_partial", ""),
            responses::ev_output_text_delta("partial answer"),
        ],
    ]])
    .await;
    let test = test_codex()
        .with_config(|config| {
            config.model_provider.request_max_retries = Some(0);
            config.model_provider.stream_max_retries = Some(0);
        })
        .build_with_websocket_server(&server)
        .await?;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "answer once".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let mut deltas = String::new();
    let mut warnings = Vec::new();
    let terminal = wait_for_event(&test.codex, |event| {
        match event {
            EventMsg::AgentMessageContentDelta(delta) => deltas.push_str(&delta.delta),
            EventMsg::Warning(warning) => warnings.push(warning.message.clone()),
            _ => {}
        }
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let EventMsg::TurnComplete(terminal) = terminal else {
        unreachable!("predicate guarantees a turn terminal");
    };
    assert_eq!(deltas, "partial answer");
    assert!(terminal.error.is_some());
    assert_eq!(server.single_connection().len(), 2);
    assert!(
        warnings
            .iter()
            .all(|warning| !warning.starts_with("Falling back from WebSockets"))
    );
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connection_failure_pauses_retry_budget_until_provider_is_reachable() -> anyhow::Result<()>
{
    skip_if_no_network!(Ok(()));

    let bootstrap_server = responses::start_mock_server().await;
    let unavailable_listener = TcpListener::bind("127.0.0.1:0")?;
    let unavailable_address = unavailable_listener.local_addr()?;
    drop(unavailable_listener);

    let TestCodex { codex, .. } = test_codex()
        .with_config(move |config| {
            config.model_provider.base_url = Some(format!("http://{unavailable_address}/v1"));
            config.model_provider.request_max_retries = Some(0);
            config.model_provider.stream_max_retries = Some(1);
            config.model_provider.supports_websockets = false;
        })
        .build_with_auto_env(&bootstrap_server)
        .await?;

    codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "recover after the network returns".into(),
            text_elements: Vec::new(),
        }]))
        .await?;

    let EventMsg::StreamError(connection_error) =
        wait_for_event(&codex, |event| matches!(event, EventMsg::StreamError(_))).await
    else {
        unreachable!("predicate guarantees a stream error event");
    };
    assert_eq!(
        connection_error.message,
        "Reconnecting... waiting for network"
    );

    let recovered_server = MockServer::builder()
        .listener(TcpListener::bind(unavailable_address)?)
        .start()
        .await;
    let response_mock = responses::mount_sse_sequence(
        &recovered_server,
        vec![sse_incomplete(), responses::sse_completed("resp_recovered")],
    )
    .await;

    let EventMsg::StreamError(stream_error) =
        wait_for_event(&codex, |event| matches!(event, EventMsg::StreamError(_))).await
    else {
        unreachable!("predicate guarantees a stream error event");
    };
    assert_eq!(stream_error.message, "Reconnecting... 1/1");

    let EventMsg::TurnComplete(completed) =
        wait_for_event(&codex, |event| matches!(event, EventMsg::TurnComplete(_))).await
    else {
        unreachable!("predicate guarantees a turn complete event");
    };

    assert_eq!(completed.error, None);
    assert_eq!(response_mock.requests().len(), 2);

    Ok(())
}
