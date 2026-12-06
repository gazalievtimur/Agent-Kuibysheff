import path from "node:path";

/** Pure workspace layout joins (no vscode, no fs). */

export function kuibysheffRoot(workspaceRoot) {
  return path.join(workspaceRoot, ".kuibysheff");
}

export function agentsRoot(workspaceRoot) {
  return path.join(kuibysheffRoot(workspaceRoot), "protected", "agents");
}

export function agentDir(workspaceRoot, agentId) {
  return path.join(agentsRoot(workspaceRoot), agentId);
}

export function agentConfigPath(workspaceRoot, agentId) {
  return path.join(agentDir(workspaceRoot, agentId), "agent-config.yaml");
}

export function runsRoot(workspaceRoot) {
  return path.join(kuibysheffRoot(workspaceRoot), "runs", "vscode-active");
}

export function stageHome(workspaceRoot, stage) {
  return path.join(runsRoot(workspaceRoot), `stage${stage}`, "home");
}

export function artifactsRoot(workspaceRoot) {
  return path.join(runsRoot(workspaceRoot), "artifacts");
}

export function chatStarterPath(workspaceRoot, stage) {
  return path.join(stageHome(workspaceRoot, stage), "CHAT_STARTER.txt");
}

export function stagePromptPath(workspaceRoot, stage) {
  return path.join(stageHome(workspaceRoot, stage), "stage_prompt.md");
}