//! The tools collaboration serves, what they take and what they answer.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::mcp::protocol::Tool;

pub const INSTRUCTIONS: &str = "\
A message from another harmonium agent carries its agent id in from. \
To answer one, call send_message with to set to its from value, your text, and reply_to set to its msg_id. \
The first message to an agent may wait for the user to allow it.

list_agents lists the agents you can message (scope \"project\" by default, \"all\" for every project). \
list_projects lists the projects harmonium manages. \
spawn_agent starts a new agent, with your own command and environment, on a task in one of those projects; \
harmonium asks the user to confirm it first, so the call can take a while and can come back declined. \
close_after_merge closes you once another agent has merged your branch: harmonium checks with git, \
without asking the user, that your commits are in that agent's checkout and that your branch has \
no open pull request, and refuses otherwise.";

pub fn tools() -> Vec<Tool> {
    let tool = |name: &str, description: &str, input_schema: Value, waits_on_user: bool| Tool {
        name: name.into(),
        description: description.into(),
        input_schema,
        waits_on_user,
        file_params: Vec::new(),
    };
    vec![
        tool(
            "list_agents",
            "List the harmonium agents you can message: id (what send_message takes as `to`), \
             name, project, branch, status and activity. status is \"running\" or \"stopped\": \
             whether the agent's session is up (a stopped agent is started when messaged). \
             activity, for a running agent, is \"working\" (mid-turn), \"waiting\" (stopped on a \
             question or permission prompt for the user) or \"done\" (finished its turn). It is \
             absent for agents that do not report it and for stopped ones: absent means unknown, \
             not idle or done. It can lag the agent by a moment, and an agent interrupted by the \
             user may still say \"working\" for up to a minute.",
            json!({
                "type": "object",
                "properties": {
                    "scope": {
                        "type": "string",
                        "enum": ["project", "all"],
                        "description": "\"project\" (default): agents in your project; \"all\": every project."
                    }
                }
            }),
            false,
        ),
        tool(
            "send_message",
            "Send a message to another harmonium agent. It arrives in that agent's session as a \
             <channel source=\"harmonium\"> event from you. The first message to a given agent may \
             wait for the user to allow it, and an agent that is not running is started first, so \
             this can take a while and fails if the user declines. Returns the new message's msg_id.",
            json!({
                "type": "object",
                "properties": {
                    "to": { "type": "string", "description": "Recipient agent id (the `from` of a message you received, or an id from list_agents)." },
                    "text": { "type": "string", "description": "The message." },
                    "reply_to": { "type": "string", "description": "msg_id of the message this answers, if it answers one." }
                },
                "required": ["to", "text"]
            }),
            true,
        ),
        tool(
            "list_projects",
            "List the projects harmonium manages: name (what spawn_agent takes as `project`), \
             path, default branch and number of agents.",
            json!({ "type": "object", "properties": {} }),
            false,
        ),
        tool(
            "spawn_agent",
            "Start a new harmonium agent on a task, like the user does from the spawn dialog. \
             It runs with your own command and environment. Harmonium asks the user to confirm \
             before spawning, so this can take minutes and fails if the user declines. Returns the \
             new agent's id and name, which send_message accepts right away.",
            json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Project name, from list_projects." },
                    "task": { "type": "string", "description": "Plain-language description of the task for the new agent." },
                    "workspace": {
                        "type": "string",
                        "enum": ["auto", "new_worktree", "repo_root"],
                        "description": "\"auto\" (default): derived from the task; \"new_worktree\": a worktree on its own branch; \"repo_root\": directly in the repository's own checkout, no worktree."
                    },
                    "base_branch": {
                        "type": "string",
                        "description": "Branch to fork the new agent's branch from. Omit to let harmonium pick one from the task. Implies a new worktree, so it cannot be combined with \"repo_root\"."
                    }
                },
                "required": ["project", "task"]
            }),
            true,
        ),
        tool(
            "close_after_merge",
            "Close this agent once its branch has been merged into another agent's: its session \
             ends and its worktree is deleted; the branch is kept. Harmonium checks with git, \
             not with any agent, that this agent's HEAD and branch are both contained in the \
             commit `merged_into` has checked out, and makes the checks removing an agent by \
             hand makes, such as no uncommitted changes. It also refuses while the branch has an \
             open pull request on GitHub, which is where that branch is to be merged. If any \
             check fails, nothing happens and the answer says why. The user is not asked. \
             On success this session ends, so make it your last call.",
            json!({
                "type": "object",
                "properties": {
                    "merged_into": {
                        "type": "string",
                        "description": "Id of the agent whose branch your branch was merged into, from list_agents."
                    }
                },
                "required": ["merged_into"]
            }),
            false,
        ),
    ]
}

/// A call to one of [`tools`], its arguments read.
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    ListAgents(ListAgentsParams),
    ListProjects,
    SendMessage(SendMessageParams),
    SpawnAgent(SpawnAgentParams),
    CloseAfterMerge(CloseAfterMergeParams),
}

impl Request {
    pub fn parse(tool: &str, params: Value) -> Result<Self, String> {
        let invalid = |e: serde_json::Error| format!("invalid arguments for {tool}: {e}");
        Ok(match tool {
            "list_agents" => Self::ListAgents(serde_json::from_value(params).map_err(invalid)?),
            "list_projects" => Self::ListProjects,
            "send_message" => Self::SendMessage(serde_json::from_value(params).map_err(invalid)?),
            "spawn_agent" => Self::SpawnAgent(serde_json::from_value(params).map_err(invalid)?),
            "close_after_merge" => {
                Self::CloseAfterMerge(serde_json::from_value(params).map_err(invalid)?)
            }
            other => return Err(format!("unknown tool: {other}")),
        })
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct ListAgentsParams {
    /// Which agents to list; [`Scope::Project`] when absent.
    #[serde(default)]
    pub scope: Option<Scope>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Agents in the caller's project.
    Project,
    /// Agents in every project.
    All,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SendMessageParams {
    /// Recipient agent id, as `list_agents` reports it.
    pub to: String,
    pub text: String,
    /// The `msg_id` of the message this one answers, if any.
    #[serde(default)]
    pub reply_to: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SpawnAgentParams {
    /// Project name, as `list_projects` reports it.
    pub project: String,
    /// Plain-language task description, as typed into the spawn dialog.
    pub task: String,
    /// Where the agent works; [`WorkspaceMode::Auto`] when absent.
    #[serde(default)]
    pub workspace: Option<WorkspaceMode>,
    /// Branch to fork the new agent's branch from, instead of the one the
    /// planner would pick.
    #[serde(default)]
    pub base_branch: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct CloseAfterMergeParams {
    /// The agent whose checkout must contain the caller's work, by id or a
    /// name only it has.
    pub merged_into: String,
}

/// The spawn dialog's Workspace row; same names as the app's own
/// `WorkspaceMode`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceMode {
    Auto,
    NewWorktree,
    RepoRoot,
}

impl From<WorkspaceMode> for crate::state::WorkspaceMode {
    fn from(mode: WorkspaceMode) -> Self {
        match mode {
            WorkspaceMode::Auto => Self::Auto,
            WorkspaceMode::NewWorktree => Self::NewWorktree,
            WorkspaceMode::RepoRoot => Self::RepoRoot,
        }
    }
}

/// Result of `list_agents`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ListAgentsResult {
    pub agents: Vec<AgentInfo>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AgentInfo {
    /// Stable id; what `send_message` takes as `to`.
    pub id: String,
    /// Display name, as shown in the sidebar.
    pub name: String,
    /// Name of the project the agent belongs to.
    pub project: String,
    /// Branch the agent works on, if it has one of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Whether the agent's session is up: `"running"` or `"stopped"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// What a running session is doing, when the app can tell. Absent when
    /// it cannot — the session is stopped, or does not report it — which
    /// says nothing either way, and is not [`Activity::Done`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<Activity>,
    /// True for the agent making the request.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_self: bool,
}

/// What a session is doing, as the app's extensions report it.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    /// In the middle of a turn.
    Working,
    /// Stopped on a question to the user or a permission prompt.
    Waiting,
    /// Finished its turn; waiting for the next prompt or message.
    Done,
}

impl From<crate::extension::Activity> for Activity {
    fn from(activity: crate::extension::Activity) -> Self {
        match activity {
            crate::extension::Activity::Working => Self::Working,
            crate::extension::Activity::Waiting => Self::Waiting,
            crate::extension::Activity::Done => Self::Done,
        }
    }
}

/// Result of `list_projects`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ListProjectsResult {
    pub projects: Vec<ProjectInfo>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ProjectInfo {
    /// What `spawn_agent` takes as `project`.
    pub name: String,
    /// The repository's path on disk.
    pub path: String,
    /// Branch new worktrees start from.
    pub default_branch: String,
    /// Number of agents currently in the project.
    pub agent_count: usize,
}

impl From<crate::extension::ProjectInfo> for ProjectInfo {
    fn from(project: crate::extension::ProjectInfo) -> Self {
        Self {
            name: project.name,
            path: project.path.to_string_lossy().into_owned(),
            default_branch: project.default_branch,
            agent_count: project.agent_count,
        }
    }
}

/// Result of `send_message`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SendMessageResult {
    /// Id the recipient sees as the message's `msg_id`.
    pub msg_id: String,
}

/// Result of `spawn_agent`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SpawnAgentResult {
    /// The new agent's id; it can be messaged right away.
    pub agent_id: String,
    pub name: String,
}

/// Result of `close_after_merge`, should the session still be there to
/// read it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct CloseAfterMergeResult {
    /// The commit found to contain this agent's work.
    pub merged_into_commit: String,
    pub merged_into_name: String,
}

#[cfg(test)]
mod tests {
    /// The description is all an agent knows about the values, so it has to
    /// name each one the wire can carry — and say what a missing one means.
    /// It lives here with the description: the binary serves whatever the
    /// app welcomes it with and has no say in the wording.
    #[test]
    fn list_agents_says_what_every_status_and_activity_means() {
        let tools = tools();
        let list = tools
            .iter()
            .find(|tool| tool.name == "list_agents")
            .unwrap();
        let description = &list.description;
        let activities = [Activity::Working, Activity::Waiting, Activity::Done]
            .map(|activity| serde_json::to_value(activity).unwrap());
        for value in activities.iter().map(|value| value.to_string()) {
            assert!(description.contains(&value), "{value} is not described");
        }
        for value in ["\"running\"", "\"stopped\""] {
            assert!(description.contains(value), "{value} is not described");
        }
        assert!(description.contains("absent means unknown"));
    }

    use super::*;

    #[test]
    fn every_tool_offered_parses_and_nothing_else_does() {
        for tool in tools() {
            let args = match tool.name.as_str() {
                "send_message" => json!({"to": "a", "text": "t"}),
                "spawn_agent" => json!({"project": "p", "task": "t"}),
                "close_after_merge" => json!({"merged_into": "b"}),
                _ => json!({}),
            };
            assert!(Request::parse(&tool.name, args).is_ok(), "{}", tool.name);
        }
        assert!(Request::parse("nope", json!({})).is_err());
    }

    #[test]
    fn missing_optional_arguments_are_fine_and_wrong_ones_are_not() {
        assert_eq!(
            Request::parse("list_agents", json!({})),
            Ok(Request::ListAgents(ListAgentsParams { scope: None }))
        );
        assert_eq!(
            Request::parse(
                "send_message",
                json!({"to": "a", "text": "b", "reply_to": null})
            ),
            Ok(Request::SendMessage(SendMessageParams {
                to: "a".into(),
                text: "b".into(),
                reply_to: None
            }))
        );
        let error = Request::parse(
            "spawn_agent",
            json!({"project": "p", "task": "t", "workspace": "elsewhere"}),
        )
        .unwrap_err();
        assert!(
            error.starts_with("invalid arguments for spawn_agent"),
            "{error}"
        );
    }

    #[test]
    fn tools_that_wait_on_the_user_say_so() {
        let waiting: Vec<String> = tools()
            .into_iter()
            .filter(|tool| tool.waits_on_user)
            .map(|tool| tool.name)
            .collect();
        assert_eq!(waiting, ["send_message", "spawn_agent"]);
    }
}
