// Runs the launcher registration test suite in its own isolated Node test process.
import { registerLauncherRegistrationTests } from "./test-launcher-registration-fixtures.mjs";
import {
  appendWhenReleasedSource,
  copiedLauncherFiles,
  isolatedDetachedRepository,
  repository,
  stage,
  workerExit,
} from "./test-launcher-test-fixtures.mjs";

registerLauncherRegistrationTests({
  repository,
  isolatedDetachedRepository,
  stage,
  appendWhenReleasedSource,
  workerExit,
  copiedLauncherFiles,
});
