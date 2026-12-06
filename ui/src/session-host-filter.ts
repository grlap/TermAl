// Owns host matching, host choices, and host-scoped project choices/selection
// for session lists using already loaded data.
// Does not fetch host/session state or own status, search or row windows.
import { ALL_PROJECTS_FILTER_ID } from "./project-filters";
import {
  LOCAL_REMOTE_ID,
  remoteDisplayName,
  resolveProjectRemoteId,
  resolveSessionRemoteId,
} from "./remotes";
import { isSessionVisibleInSessionList } from "./session-list-filter";
import type { ComboboxOption } from "./session-model-utils";
import type { Project, RemoteConfig, Session } from "./types";

export const ALL_SESSION_HOSTS = "__all_hosts__";

export function filterSessionsByHost(
  sessions: Session[], host: string, projects: ReadonlyMap<string, Project>,
): Session[] {
  if (host === ALL_SESSION_HOSTS) return sessions;
  return sessions.filter(session =>
    resolveSessionRemoteId(session, session.projectId ? projects.get(session.projectId) : null) === host);
}

export function filterSessionProjectOptions(
  projectOptions: readonly ComboboxOption[],
  host: string,
  projects: readonly Project[],
  sessions: readonly Session[],
  projectLookup: ReadonlyMap<string, Project>,
): readonly ComboboxOption[] {
  if (host === ALL_SESSION_HOSTS) return projectOptions;
  const availableProjectIds = new Set<string>();
  for (const project of projects) {
    if (resolveProjectRemoteId(project) === host) {
      availableProjectIds.add(project.id);
    }
  }
  for (const session of sessions) {
    if (!session.projectId || !isSessionVisibleInSessionList(session)) continue;
    const project = projectLookup.get(session.projectId);
    if (!project) continue;
    if (resolveSessionRemoteId(session, project) === host) {
      availableProjectIds.add(project.id);
    }
  }
  return projectOptions.filter(
    option => option.value === ALL_PROJECTS_FILTER_ID || availableProjectIds.has(option.value),
  );
}

export function resolveEffectiveSessionProjectId(
  selectedProjectId: string,
  projectOptions: readonly ComboboxOption[],
): string {
  if (selectedProjectId === ALL_PROJECTS_FILTER_ID) return ALL_PROJECTS_FILTER_ID;
  return projectOptions.some(option => option.value === selectedProjectId)
    ? selectedProjectId
    : ALL_PROJECTS_FILTER_ID;
}

export function sessionHostOptions(remotes: ReadonlyMap<string, RemoteConfig>): ComboboxOption[] {
  return [
    { value: ALL_SESSION_HOSTS, label: "All hosts" },
    { value: LOCAL_REMOTE_ID, label: "Local", description: "This machine" },
    ...Array.from(remotes.values()).filter(remote => remote.id !== LOCAL_REMOTE_ID).map(remote => ({
      value: remote.id,
      label: remoteDisplayName(remote),
      description: remote.host || undefined,
    })),
  ];
}
