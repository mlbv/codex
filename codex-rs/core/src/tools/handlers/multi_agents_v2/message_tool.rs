//! Shared argument parsing and dispatch for native V2 and V3 agent messages.

use super::analytics::ToolCallAnalytics;
use super::*;
use crate::TurnStartOptions;
use crate::agent::api::AgentInput;
use crate::agent::api::AgentTarget;
use crate::agent::api::SendRequest;
use crate::agent::child_config::build_agent_resume_config;
use crate::agent::helper_daybreak::turn::explicit_program_for_agent;
use crate::agent::types::MessageDeliveryMode;
use crate::tools::context::FunctionToolOutput;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
/// Input for the MultiAgentV2 `send_message` tool.
pub(crate) struct SendMessageArgs {
    pub(crate) target: String,
    pub(crate) message: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
/// Input for the MultiAgentV2 `followup_task` tool.
pub(crate) struct FollowupTaskArgs {
    pub(crate) target: String,
    pub(crate) message: String,
}

pub(super) fn message_content(message: String) -> Result<String, FunctionCallError> {
    if message.trim().is_empty() {
        return Err(FunctionCallError::RespondToModel(
            "Empty message can't be sent to an agent".to_string(),
        ));
    }
    Ok(message)
}

/// Handles the shared MultiAgentV2 message flow for both `send_message` and `followup_task`.
pub(super) async fn handle_message_string_tool(
    invocation: ToolInvocation,
    mode: MessageDeliveryMode,
    target: String,
    message: String,
    analytics: &mut ToolCallAnalytics,
) -> Result<FunctionToolOutput, FunctionCallError> {
    let message = message_content(message)?;
    let ToolInvocation {
        session,
        step_context,
        call_id,
        source,
        ..
    } = invocation;
    let turn = step_context.turn.clone();
    let broadcast = cfg!(feature = "claude-code")
        && session.enabled(codex_features::Feature::ClaudeDelegation)
        && target == "*";
    #[cfg(feature = "claude-code")]
    let receivers = if broadcast {
        crate::claude_code::delegation::native_message_targets(
            &session,
            &turn.session_source,
            &target,
        )
        .await
        .unwrap()
    } else {
        vec![resolve_agent_target(&session, &turn, &target).await?]
    };
    #[cfg(not(feature = "claude-code"))]
    let receivers = vec![resolve_agent_target(&session, &turn, &target).await?];
    let resume_config =
        build_agent_resume_config(&turn).map_err(FunctionCallError::RespondToModel)?;
    analytics.set_receivers(receivers.clone());
    for receiver_thread_id in receivers {
        #[cfg(feature = "claude-code")]
        if mode == MessageDeliveryMode::TriggerTurn {
            crate::claude_code::delegation::native_followup(&session, receiver_thread_id).await?;
        }
        let receipt = session
            .services
            .agent_control
            .send(SendRequest {
                caller: session.thread_id,
                target: AgentTarget::Id(receiver_thread_id),
                resume_config: resume_config.clone(),
                input: AgentInput::Message {
                    message: agent_message_from_tool(message.clone(), &source),
                    mode,
                    source_response_id: step_context.source_response_id.get().cloned(),
                    source_tool_call_id: session
                        .services
                        .rollout_thread_trace
                        .is_enabled()
                        .then(|| call_id.clone()),
                },
                start_options: TurnStartOptions {
                    parent_turn_id: (mode != MessageDeliveryMode::QueueOnly)
                        .then(|| turn.sub_id.clone()),
                    root_turn_id: turn.turn_metadata_state.root_turn_id(),
                    turn_trigger: turn.turn_metadata_state.current_turn_trigger(),
                    cyber_access_program: explicit_program_for_agent(&turn),
                    ..Default::default()
                },
            })
            .await
            .map_err(|err| collab_v2_agent_error(receiver_thread_id, err))?;
        let receiver_agent_path = receipt.metadata.agent_path.ok_or_else(|| {
            FunctionCallError::RespondToModel("target agent is missing an agent_path".to_string())
        })?;
        emit_sub_agent_activity(
            &session,
            &turn,
            SubAgentActivityItem {
                model: None,
                reasoning_effort: None,
                id: if broadcast {
                    format!("{call_id}-{receiver_thread_id}")
                } else {
                    call_id.to_string()
                },
                agent_thread_id: receiver_thread_id,
                agent_path: receiver_agent_path,
                kind: SubAgentActivityKind::Interacted,
            },
        )
        .await;
    }

    Ok(FunctionToolOutput::from_text(String::new(), Some(true)))
}
