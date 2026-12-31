#[path = "control_support.rs"]
pub mod support;

use deskdive::models::{
    Brain, BrainEvent, BrainInput, Ctx, Input, ModelBundle, NoopDecider, Output, brain::Usage,
};
use std::sync::atomic::{AtomicU64, Ordering};

use deskdive::{control::*, desktop::InputKind};
use std::{sync::Arc, time::Duration};
use support::{Harness, config, envelope, query_click};
use tokio::time::timeout;

#[tokio::test]
async fn untrusted_commands_cannot_request_memory_writes_or_reset_safety() {
    let io = Arc::new(Harness::default());
    let handle = io.start().await;
    let before = handle.status().await.unwrap();
    for origin in [
        CommandOrigin::Model,
        CommandOrigin::Mcp,
        CommandOrigin::Acp,
        CommandOrigin::ProvisionalSpeech,
    ] {
        for command in [
            "remember secret",
            "/remember secret",
            "reset_session",
            "reset safety",
            "write memory.md secret",
        ] {
            let result = timeout(
                Duration::from_secs(1),
                handle.command_with_origin(origin, command.into()),
            )
            .await;
            assert!(
                matches!(result, Ok(Err(ControlError::InvalidRequest(_)))),
                "{origin:?} {command} {result:?}"
            );
        }
    }
    assert_eq!(handle.status().await.unwrap(), before);
    assert!(io.brains.lock().unwrap().is_empty());
    assert!(io.retired.lock().unwrap().is_empty());
}

#[tokio::test]
async fn reset_drains_the_stream_rotates_authority_and_keeps_memory_and_mode() {
    let io = Arc::new(Harness::default());
    let mut cfg = config();
    cfg.memory.enabled = true;
    cfg.execution_mode = ExecutionMode::Guide;
    let handle = io.start_with_config(cfg.clone()).await;
    handle.command("inspect".into()).await.unwrap();
    let before = handle.status().await.unwrap();
    let (ctx, old) = io.brains.lock().unwrap()[0].clone();
    let reason = SessionResetReason::UserRequested;
    let reset = handle.reset_session(reason).await.unwrap();
    let after = handle.status().await.unwrap();
    assert_ne!(after.session_id, before.session_id);
    assert_eq!(
        reset,
        SessionResetOutcome::Reset {
            session_id: after.session_id.clone(),
            reason
        }
    );
    assert!(ctx.cancellation_token.is_cancelled() && old.is_closed());
    assert_eq!(
        io.retired.lock().unwrap().as_slice(),
        std::slice::from_ref(&before.session_id)
    );
    assert!(after.observation_id.is_none());
    assert!(matches!(
        handle.submit(envelope(&before), query_click("OK")).await,
        Ok(ResultMsg::Nack { .. })
    ));
    handle.command("inspect again".into()).await.unwrap();
    let ctx = io.brains.lock().unwrap()[1].0.clone();
    assert_eq!(ctx.memory, cfg.memory);
    assert_eq!(ctx.session_id, after.session_id);
    assert_eq!(ctx.execution_mode, ExecutionMode::Guide);
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn reset_cannot_clear_takeover_or_break_double_escape() {
    let io = Arc::new(Harness::default());
    let handle = io.start().await;
    handle.command("inspect".into()).await.unwrap();
    let escape = || {
        io.physical(InputKind::Key {
            key: "Escape".into(),
            pressed: true,
        })
    };
    escape();
    assert_eq!(handle.status().await.unwrap().state, SessionState::Paused);
    handle
        .reset_session(SessionResetReason::ProfileChanged)
        .await
        .unwrap();
    assert_eq!(handle.status().await.unwrap().state, SessionState::Paused);
    escape();
    assert_eq!(
        handle.status().await.unwrap().state,
        SessionState::Terminated
    );
}

#[tokio::test(start_paused = true)]
async fn idle_mcp_ignores_escape_while_ready_but_still_interrupts_active_control() {
    let io = Arc::new(Harness::default());
    let cfg = ControlConfig {
        ignore_idle_escape: true,
        ..config()
    };
    let handle = io.start_with_config(cfg).await;
    let escape = || {
        io.physical(InputKind::Key {
            key: "Escape".into(),
            pressed: true,
        })
    };

    // Single and rapid double Escape while completely idle must not pause or terminate MCP.
    assert_eq!(handle.status().await.unwrap().state, SessionState::Ready);
    escape();
    escape();
    assert_eq!(handle.status().await.unwrap().state, SessionState::Ready);

    // Once active automation starts, Escape must immediately pause and double-Escape terminate.
    handle.command("inspect".into()).await.unwrap();
    escape();
    assert_eq!(handle.status().await.unwrap().state, SessionState::Paused);
    escape();
    assert_eq!(
        handle.status().await.unwrap().state,
        SessionState::Terminated
    );
}

#[tokio::test(start_paused = true)]
async fn physical_takeover_yields_and_auto_resumes_after_user_stops() {
    let io = Arc::new(Harness::default());
    let cfg = ControlConfig {
        ignore_idle_escape: true,
        auto_resume_on_user_idle: Some(Duration::from_millis(1800)),
        ..config()
    };
    let handle = io.start_with_config(cfg).await;
    handle.command("inspect".into()).await.unwrap();

    // User clicks mouse mid-action -> immediately yields to Paused (PhysicalTakeover).
    io.physical(InputKind::Button {
        button: deskdive::desktop::MouseButton::Left,
        pressed: true,
        on_overlay: false,
    });
    assert_eq!(handle.status().await.unwrap().state, SessionState::Paused);

    // Still paused after 1.0s (< 1.8s idle window).
    tokio::time::advance(Duration::from_millis(1000)).await;
    tokio::task::yield_now().await;
    assert_eq!(handle.status().await.unwrap().state, SessionState::Paused);

    // User keeps typing -> slides the 1.8s idle window forward.
    io.physical(InputKind::Key {
        key: "a".into(),
        pressed: true,
    });
    assert_eq!(handle.status().await.unwrap().state, SessionState::Paused);
    tokio::time::advance(Duration::from_millis(1000)).await;
    tokio::task::yield_now().await;
    assert_eq!(handle.status().await.unwrap().state, SessionState::Paused);

    // Once user stops for >= 1.8s, session automatically resumes to Ready with no manual click.
    tokio::time::advance(Duration::from_millis(900)).await;
    tokio::task::yield_now().await;
    assert_eq!(handle.status().await.unwrap().state, SessionState::Ready);
}

#[tokio::test(start_paused = true)]
async fn ready_session_reports_physical_idle_remaining_after_local_input() {
    let io = Arc::new(Harness::default());
    let handle = io
        .start_with_config(ControlConfig {
            auto_resume_on_user_idle: Some(Duration::from_millis(1800)),
            ..config()
        })
        .await;
    assert_eq!(handle.status().await.unwrap().state, SessionState::Ready);
    assert_eq!(
        handle.status().await.unwrap().physical_idle_remaining_ms,
        None
    );
    io.physical(InputKind::Button {
        button: deskdive::desktop::MouseButton::Left,
        pressed: true,
        on_overlay: false,
    });
    tokio::task::yield_now().await;
    let remaining = handle.status().await.unwrap().physical_idle_remaining_ms;
    assert!(
        remaining.is_some_and(|ms| (1..=1800).contains(&ms)),
        "{remaining:?}"
    );
    assert_eq!(handle.status().await.unwrap().state, SessionState::Ready);
    tokio::time::advance(Duration::from_millis(1800)).await;
    tokio::task::yield_now().await;
    assert_eq!(
        handle.status().await.unwrap().physical_idle_remaining_ms,
        None
    );
    assert_eq!(handle.status().await.unwrap().state, SessionState::Ready);
}

#[tokio::test(start_paused = true)]
async fn ready_actuation_is_blocked_while_local_input_idle_window_is_open() {
    let io = Arc::new(Harness::default());
    let handle = io
        .start_with_config(ControlConfig {
            auto_resume_on_user_idle: Some(Duration::from_millis(1800)),
            ..config()
        })
        .await;
    io.physical(InputKind::Button {
        button: deskdive::desktop::MouseButton::Left,
        pressed: true,
        on_overlay: false,
    });
    tokio::task::yield_now().await;
    let status = handle.status().await.unwrap();
    assert_eq!(status.state, SessionState::Ready);
    let result = handle
        .submit(envelope(&status), Update::Ready(Action::Text("hi".into())))
        .await;
    assert!(
        matches!(result, Err(ControlError::Blocked(SessionState::Paused))),
        "{result:?}"
    );
    assert_eq!(
        handle.status().await.unwrap().pause_cause,
        Some(PauseCause::PhysicalTakeover)
    );
}

struct Metered {
    io: Arc<Harness>,
    tokens: AtomicU64,
}

impl Brain for Metered {
    fn usage(&self) -> Usage {
        Usage {
            output_tokens: self.tokens.load(Ordering::Relaxed),
            ..Default::default()
        }
    }
    fn open(&self, ctx: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
        self.io.open(ctx, input)
    }
}

async fn priced_control() -> (Arc<Harness>, Arc<Metered>, ControlHandle) {
    let io = Arc::new(Harness::default());
    let brain = Arc::new(Metered {
        io: io.clone(),
        tokens: AtomicU64::new(4),
    });
    let models = ModelBundle {
        decider: Arc::new(NoopDecider),
        brain: brain.clone(),
        speech: io.clone(),
        motor: io.clone(),
        verify: io.clone(),
        capabilities: io.capabilities,
    };
    let cfg = ControlConfig {
        max_session_micro_usd: Some(10),
        ..config()
    };
    let handle =
        ControlHandle::start_with_pricing(cfg, io.clone(), io.clone(), None, models, |usage| {
            Some(usage.output_tokens * 2)
        })
        .await
        .unwrap();
    (io, brain, handle)
}

#[tokio::test]
async fn priced_usage_adds_the_new_meter_to_retired_spending_after_reset() {
    let (io, brain, handle) = priced_control().await;
    handle.command("inspect".into()).await.unwrap();
    handle
        .reset_session(SessionResetReason::UserRequested)
        .await
        .unwrap();
    // The first session spent 8 micro-USD. The new meter adds 2 to reach 10.
    brain.tokens.store(1, Ordering::Relaxed);
    assert!(
        matches!(handle.command("inspect again".into()).await, Err(ControlError::InvalidRequest(reason)) if reason.contains("spending"))
    );
    assert_eq!(io.brains.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn priced_usage_blocks_actions_and_new_streams_at_the_ceiling_across_reset() {
    let (io, brain, handle) = priced_control().await;
    handle.command("inspect".into()).await.unwrap();
    let tx = io.brains.lock().unwrap()[0].1.clone();
    brain.tokens.store(5, Ordering::Relaxed);
    tx.unbounded_send(BrainEvent::Update {
        envelope: envelope(&handle.status().await.unwrap()),
        update: query_click("OK"),
    })
    .unwrap();
    timeout(Duration::from_secs(2), async {
        while handle.status().await.unwrap().state != SessionState::Paused {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(io.applied.lock().unwrap().is_empty());
    handle
        .reset_session(SessionResetReason::UserRequested)
        .await
        .unwrap();
    brain.tokens.store(0, Ordering::Relaxed);
    handle.resume().await.unwrap();
    assert!(
        matches!(handle.command("inspect again".into()).await, Err(ControlError::InvalidRequest(reason)) if reason.contains("spending"))
    );
    assert_eq!(io.brains.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn unknown_pricing_reports_an_unverifiable_limit_instead_of_zero_cost() {
    let io = Arc::new(Harness::default());
    let handle = io
        .start_with_config(ControlConfig {
            max_session_micro_usd: Some(10),
            ..config()
        })
        .await;
    let mut events = handle.events().await.unwrap();
    handle.command("inspect".into()).await.unwrap();
    let mut warned = false;
    while let Ok(event) = events.try_recv() {
        if let SessionEvent::Error(message) = event {
            assert!(message.contains("pricing unavailable"));
            warned = true;
        }
    }
    assert!(warned);
}
