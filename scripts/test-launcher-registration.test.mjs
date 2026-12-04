// Runs the launcher registration test suite in its own isolated Node test process.
import { registerLauncherRegistrationTests } from "./test-launcher-registration-fixtures.mjs";
import {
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
  workerExit,
  copiedLauncherFiles,
});
