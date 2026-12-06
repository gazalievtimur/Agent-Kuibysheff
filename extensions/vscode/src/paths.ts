import * as fs from "fs";
import * as path from "path";
import * as vscode from "vscode";
import {
  agentConfigPath,
  agentDir,
  agentsRoot,
  artifactsRoot as layoutArtifactsRoot,
  chatStarterPath as layoutChatStarterPath,
  kuibysheffRoot,
  runsRoot,
  stageHome,
  stagePromptPath as layoutStagePromptPath,
} from "./pathLayout.mjs";

export const AGENT_PROFILES = [
  { id: "1c-intake", stage: "1", home: "runs/vscode-active/stage1/home" },
  { id: "1c-analyst", stage: "2", home: "runs/vscode-active/stage2/home" },
  { id: "1c-coder", stage: "3", home: "runs/vscode-active/stage3/home" },
  { id: "1c-implementer", stage: "4", home: "runs/vscode-active/stage4/home" },
] as const;

export type AgentProfileId = (typeof AGENT_PROFILES)[number]["id"];

export {
  agentConfigPath,
  agentDir,
  agentsRoot,
  kuibysheffRoot,
  runsRoot,
  stageHome,
};

export function getWorkspaceRoot(): string | undefined {
  return vscode.workspace.workspaceFolders?.[0]?.uri.fsPath;
}

export function agentSettingsDir(workspaceRoot: string, agentId: string): string {
  return agentDir(workspaceRoot, agentId);
}

export function artifactsRoot(workspaceRoot: string): string {
  return layoutArtifactsRoot(workspaceRoot);
}

export function listAgentIds(workspaceRoot: string): string[] {
  const root = agentsRoot(workspaceRoot);
  if (!fs.existsSync(root)) {
    return [];
  }
  return fs
    .readdirSync(root, { withFileTypes: true })
    .filter((d) => d.isDirectory())
    .map((d) => d.name)
    .sort();
}

export function hasKuibysheff(workspaceRoot: string): boolean {
  return fs.existsSync(kuibysheffRoot(workspaceRoot));
}

export function profileForAgent(agentId: string) {
  return AGENT_PROFILES.find((p) => p.id === agentId);
}

export function chatStarterPath(workspaceRoot: string, stage: string): string {
  return layoutChatStarterPath(workspaceRoot, stage);
}

export function stagePromptPath(workspaceRoot: string, stage: string): string {
  return layoutStagePromptPath(workspaceRoot, stage);
}

export function artifactFlags(workspaceRoot: string): {
  brief: boolean;
  plan: boolean;
  approved: boolean;
  code: boolean;
  cfe: boolean;
} {
  const art = artifactsRoot(workspaceRoot);
  return {
    brief: fs.existsSync(path.join(art, "brief")),
    plan: fs.existsSync(path.join(art, "plan")),
    approved: fs.existsSync(path.join(art, "plan", "APPROVED")),
    code: fs.existsSync(path.join(art, "code")),
    cfe: fs.existsSync(path.join(art, "cfe")),
  };
}