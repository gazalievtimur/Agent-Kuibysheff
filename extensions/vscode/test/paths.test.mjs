import assert from "node:assert/strict";
import path from "node:path";
import test from "node:test";
import {
  agentConfigPath,
  kuibysheffRoot,
  stageHome,
} from "../src/pathLayout.mjs";

test("kuibysheff layout paths", () => {
  const ws = path.join("C:", "proj");
  assert.equal(kuibysheffRoot(ws), path.join(ws, ".kuibysheff"));
  assert.equal(
    agentConfigPath(ws, "1c-coder"),
    path.join(ws, ".kuibysheff", "protected", "agents", "1c-coder", "agent-config.yaml")
  );
  assert.equal(
    stageHome(ws, "3"),
    path.join(ws, ".kuibysheff", "runs", "vscode-active", "stage3", "home")
  );
});