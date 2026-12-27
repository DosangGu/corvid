use anyhow::Result;
use corvid_plugin_sdk::{
    HostClient, HostEvent, HostEventReceiver, PluginPermission, ServiceCall,
    WorkspaceReadFileRequest,
};
use serde::Serialize;
use uuid::Uuid;

use crate::engine::{CodeGuideEngine, EngineError, WorkspaceFileReader};
use crate::protocol::{
    AddUserQuestionPayload, CODE_GUIDE_SERVICE_ID, CreateWalkthroughPayload, FocusCodePayload,
    QuestionListResponse, ResolveUserQuestionPayload, SessionListResponse, SessionQuery,
    SetReadingRequestPayload, SetStepCompletedPayload, TOPIC_QUESTIONS_UPDATED,
    TOPIC_REQUEST_UPDATED, TOPIC_SESSION_UPDATED, TOPIC_SPOTLIGHT_CHANGED, UpsertStepPayload,
    UserReadingContext, WorkspaceQuery,
};

use crate::scm::{HostMediatedScmRunner, SCM_PR_SERVICE_ID, ScmPrService, handle_scm_service_call};

pub const CODE_GUIDE_PERMISSIONS: &[PluginPermission] = &[
    PluginPermission::ServiceProvide,
    PluginPermission::ReadWorkspaceFiles,
    PluginPermission::ReadWorkspaceGit,
];

struct SdkFileReader<'a>(&'a HostClient);

impl WorkspaceFileReader for SdkFileReader<'_> {
    fn read_file(&self, workspace_id: Uuid, relative_path: &str) -> Result<Vec<u8>, String> {
        let resp = self
            .0
            .workspace_read_file(WorkspaceReadFileRequest {
                workspace_id,
                relative_path: relative_path.to_owned(),
                max_bytes: Some(128 * 1024),
                offset: Some(0),
                host_id: None,
            })
            .map_err(|err| err.to_string())?;
        Ok(resp.content)
    }
}

pub fn run_service(client: HostClient, events: HostEventReceiver) -> Result<()> {
    client.register_services(&[CODE_GUIDE_SERVICE_ID, SCM_PR_SERVICE_ID])?;
    let mut engine = CodeGuideEngine::default();
    let scm = ScmPrService::default();
    let gh_runner = HostMediatedScmRunner(&client);
    while let Some(event) = events.next() {
        match event {
            HostEvent::Retire => break,
            HostEvent::ServiceCall(call) if call.service_id == CODE_GUIDE_SERVICE_ID => {
                handle_service_call(&client, &mut engine, &call)?;
            }
            HostEvent::ServiceCall(call) if call.service_id == SCM_PR_SERVICE_ID => {
                handle_scm_service_call(&client, &scm, &gh_runner, &call)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn respond_json<T: Serialize + ?Sized>(
    client: &HostClient,
    call_id: &str,
    value: &T,
) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    client.respond_service_call(call_id, &bytes)?;
    Ok(())
}

fn respond_engine_err(client: &HostClient, call_id: &str, err: EngineError) -> Result<()> {
    client.respond_service_error(call_id, err.code(), err.message())?;
    Ok(())
}

fn parse_arg_bytes<T: serde::de::DeserializeOwned>(
    client: &HostClient,
    call_id: &str,
    payload_json: &[u8],
) -> Result<Option<T>> {
    match serde_json::from_slice::<T>(payload_json) {
        Ok(val) => Ok(Some(val)),
        Err(err) => {
            client.respond_service_error(
                call_id,
                "InvalidArgument",
                &format!("invalid payload: {err}"),
            )?;
            Ok(None)
        }
    }
}

#[derive(serde::Deserialize)]
struct McpToolContext {
    #[serde(default)]
    workspace_id: Option<Uuid>,
    #[serde(default)]
    pane_id: Option<Uuid>,
}

#[derive(serde::Deserialize)]
struct McpCallToolPayload {
    name: String,
    #[serde(default)]
    arguments: serde_json::Value,
    #[serde(default)]
    context: Option<McpToolContext>,
}

pub fn handle_service_call(
    client: &HostClient,
    engine: &mut CodeGuideEngine,
    call: &ServiceCall,
) -> Result<()> {
    match call.method.as_str() {
        "mcp.list_tools" => {
            let tools = crate::mcp::mcp_tools_list()
                .get("tools")
                .cloned()
                .unwrap_or_else(|| serde_json::json!([]));
            respond_json(
                client,
                &call.call_id,
                &serde_json::json!({
                    "instructions": crate::mcp::CODE_GUIDE_MCP_INSTRUCTIONS,
                    "tools": tools,
                }),
            )
        }
        "mcp.call_tool" => {
            let Some(req) =
                parse_arg_bytes::<McpCallToolPayload>(client, &call.call_id, &call.payload_json)?
            else {
                return Ok(());
            };
            let (ws, pane) = req
                .context
                .map(|c| (c.workspace_id, c.pane_id))
                .unwrap_or((None, None));
            let injected = crate::mcp::inject_tool_context(&req.name, req.arguments, ws, pane);
            let bytes = serde_json::to_vec(&injected)?;
            dispatch_guide_method(client, engine, &call.call_id, &req.name, &bytes)
        }
        other => dispatch_guide_method(client, engine, &call.call_id, other, &call.payload_json),
    }
}

fn dispatch_guide_method(
    client: &HostClient,
    engine: &mut CodeGuideEngine,
    call_id: &str,
    method: &str,
    payload_json: &[u8],
) -> Result<()> {
    let reader = SdkFileReader(client);
    match method {
        "set_reading_request" => {
            let Some(payload) =
                parse_arg_bytes::<SetReadingRequestPayload>(client, call_id, payload_json)?
            else {
                return Ok(());
            };
            match engine.set_reading_request(payload) {
                Ok(req) => {
                    let _ = client.publish_service_event_json(
                        CODE_GUIDE_SERVICE_ID,
                        TOPIC_REQUEST_UPDATED,
                        &req,
                    );
                    respond_json(client, call_id, &req)
                }
                Err(err) => respond_engine_err(client, call_id, err),
            }
        }
        "get_reading_request" => {
            let Some(q) = parse_arg_bytes::<WorkspaceQuery>(client, call_id, payload_json)? else {
                return Ok(());
            };
            let req = engine.get_reading_request(q.workspace_id);
            respond_json(client, call_id, &req)
        }
        "create_walkthrough" => {
            let Some(payload) =
                parse_arg_bytes::<CreateWalkthroughPayload>(client, call_id, payload_json)?
            else {
                return Ok(());
            };
            match engine.create_walkthrough(payload, &reader) {
                Ok(session) => {
                    let _ = client.publish_service_event_json(
                        CODE_GUIDE_SERVICE_ID,
                        TOPIC_SESSION_UPDATED,
                        &session,
                    );
                    if let Some(spot) = &session.spotlight {
                        let _ = client.publish_service_event_json(
                            CODE_GUIDE_SERVICE_ID,
                            TOPIC_SPOTLIGHT_CHANGED,
                            spot,
                        );
                    }
                    respond_json(client, call_id, &session)
                }
                Err(err) => respond_engine_err(client, call_id, err),
            }
        }
        "upsert_step" => {
            let Some(payload) =
                parse_arg_bytes::<UpsertStepPayload>(client, call_id, payload_json)?
            else {
                return Ok(());
            };
            match engine.upsert_step(payload, &reader) {
                Ok(session) => {
                    let _ = client.publish_service_event_json(
                        CODE_GUIDE_SERVICE_ID,
                        TOPIC_SESSION_UPDATED,
                        &session,
                    );
                    respond_json(client, call_id, &session)
                }
                Err(err) => respond_engine_err(client, call_id, err),
            }
        }
        "focus_code" => {
            let Some(payload) = parse_arg_bytes::<FocusCodePayload>(client, call_id, payload_json)?
            else {
                return Ok(());
            };
            match engine.focus_code(payload, &reader) {
                Ok(outcome) => {
                    if let Some(session) = &outcome.updated_session {
                        let _ = client.publish_service_event_json(
                            CODE_GUIDE_SERVICE_ID,
                            TOPIC_SESSION_UPDATED,
                            session,
                        );
                    }
                    let _ = client.publish_service_event_json(
                        CODE_GUIDE_SERVICE_ID,
                        TOPIC_SPOTLIGHT_CHANGED,
                        &outcome.spotlight,
                    );
                    respond_json(client, call_id, &outcome.spotlight)
                }
                Err(err) => respond_engine_err(client, call_id, err),
            }
        }
        "get_session" => {
            let Some(q) = parse_arg_bytes::<SessionQuery>(client, call_id, payload_json)? else {
                return Ok(());
            };
            respond_json(client, call_id, &engine.get_session(q.session_id))
        }
        "list_sessions" => {
            let Some(q) = parse_arg_bytes::<WorkspaceQuery>(client, call_id, payload_json)? else {
                return Ok(());
            };
            respond_json(
                client,
                call_id,
                &SessionListResponse {
                    sessions: engine.list_sessions(q.workspace_id),
                },
            )
        }
        "update_reader_context" => {
            let Some(ctx) = parse_arg_bytes::<UserReadingContext>(client, call_id, payload_json)?
            else {
                return Ok(());
            };
            let saved = engine.update_reader_context(ctx);
            respond_json(client, call_id, &saved)
        }
        "get_reader_context" => {
            let Some(q) = parse_arg_bytes::<WorkspaceQuery>(client, call_id, payload_json)? else {
                return Ok(());
            };
            respond_json(client, call_id, &engine.get_reader_context(q.workspace_id))
        }
        "add_user_question" => {
            let Some(payload) =
                parse_arg_bytes::<AddUserQuestionPayload>(client, call_id, payload_json)?
            else {
                return Ok(());
            };
            match engine.add_user_question(payload) {
                Ok(pin) => {
                    if let Ok(questions) = engine.list_user_questions(pin.session_id) {
                        let _ = client.publish_service_event_json(
                            CODE_GUIDE_SERVICE_ID,
                            TOPIC_QUESTIONS_UPDATED,
                            &serde_json::json!({
                                "session_id": pin.session_id,
                                "questions": questions,
                            }),
                        );
                    }
                    respond_json(client, call_id, &pin)
                }
                Err(err) => respond_engine_err(client, call_id, err),
            }
        }
        "list_user_questions" => {
            let Some(q) = parse_arg_bytes::<SessionQuery>(client, call_id, payload_json)? else {
                return Ok(());
            };
            match engine.list_user_questions(q.session_id) {
                Ok(questions) => respond_json(client, call_id, &QuestionListResponse { questions }),
                Err(err) => respond_engine_err(client, call_id, err),
            }
        }
        "resolve_user_question" => {
            let Some(payload) =
                parse_arg_bytes::<ResolveUserQuestionPayload>(client, call_id, payload_json)?
            else {
                return Ok(());
            };
            match engine.resolve_user_question(payload) {
                Ok(pin) => {
                    if let Ok(questions) = engine.list_user_questions(pin.session_id) {
                        let _ = client.publish_service_event_json(
                            CODE_GUIDE_SERVICE_ID,
                            TOPIC_QUESTIONS_UPDATED,
                            &serde_json::json!({
                                "session_id": pin.session_id,
                                "questions": questions,
                            }),
                        );
                    }
                    respond_json(client, call_id, &pin)
                }
                Err(err) => respond_engine_err(client, call_id, err),
            }
        }
        "set_step_completed" => {
            let Some(payload) =
                parse_arg_bytes::<SetStepCompletedPayload>(client, call_id, payload_json)?
            else {
                return Ok(());
            };
            match engine.set_step_completed(payload) {
                Ok(session) => {
                    let _ = client.publish_service_event_json(
                        CODE_GUIDE_SERVICE_ID,
                        TOPIC_SESSION_UPDATED,
                        &session,
                    );
                    respond_json(client, call_id, &session)
                }
                Err(err) => respond_engine_err(client, call_id, err),
            }
        }
        other => {
            client.respond_service_error(
                call_id,
                "MethodNotFound",
                &format!("unknown method '{other}' on {CODE_GUIDE_SERVICE_ID}"),
            )?;
            Ok(())
        }
    }
}
