// Runs the launcher lifecycle test suite in its own isolated Node test process.
import { registerLauncherLifecycleTests } from "./test-launcher-lifecycle-tests.mjs";
import {
  copiedLauncherFiles,
  isolatedDetachedRepository,
  json,
  repository,
  stage,
} from "./test-launcher-test-fixtures.mjs";

registerLauncherLifecycleTests({
  repository,
  stage,
  json,
  isolatedDetachedRepository,
  copiedLauncherFiles,
});
