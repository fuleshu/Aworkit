import {
  lazy,
  Suspense,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import type { DesktopAdapters, RunPathAction } from "./adapters/contracts";
import {
  nativePresentationEvent,
  type NativePresentationRequest,
} from "./adapters/contracts";
import {
  ChatWorkspaceScreen,
  type ChatHistoryActionRequest,
} from "./chat/ChatWorkspaceScreen";
import { PathActionProvider } from "./chat/pathActions";
import type { RuntimeSnapshot } from "./chat/corePort";
import type { ManagementRepairCorePort } from "./management/corePort";
import { ManagementScreen } from "./shell/ManagementScreen";
import { AboutDialog } from "./shell/AboutDialog";
import { DocumentationDialog } from "./shell/DocumentationDialog";
import { NavigationPane, type Route } from "./shell/NavigationPane";
import { PaneSplitter } from "./shell/PaneSplitter";
import {
  createDesktopLayoutPort,
  type DesktopLayout,
} from "./shell/desktopLayout";
import {
  createSubagentViewPreferencePort,
  DEFAULT_SUBAGENT_VIEW,
  type SubagentViewPreference,
} from "./chat/subagentViewPreference";
import { usePaneWidth } from "./shell/usePaneWidth";
import { useChatCompletionNotices } from "./shell/useChatCompletionNotices";
import { useSettingsNavigation } from "./shell/settingsNavigation";
import { NotificationStore } from "./notifications/NotificationStore";
import { NotificationProvider } from "./notifications/NotificationContext";
import { DesktopStatusBar } from "./notifications/DesktopStatusBar";
import { bundledDefaultWorkflow } from "./workbench/bundledWorkflows";
import { createWorkflowLibraryPort } from "./workbench/corePort";
const SettingsScreen = lazy(() =>
  import("./workbench/SettingsScreen").then((module) => ({
    default: module.SettingsScreen,
  })),
);
const WorkflowEditorScreen = lazy(() =>
  import("./workbench/WorkflowEditorScreen").then((module) => ({
    default: module.WorkflowEditorScreen,
  })),
);

interface AppProps {
  readonly adapters: DesktopAdapters;
  /** Explicit test/story seam; production resolves the native core adapter. */
  readonly managementRepairCorePort?: ManagementRepairCorePort;
}
const starterWorkflow = bundledDefaultWorkflow;

/** Persistent compact desktop workbench. Feature views own no canonical state. */
export function App({ adapters, managementRepairCorePort }: AppProps): React.JSX.Element {
  const [store] = useState(() => new NotificationStore());
  useEffect(() => () => store.dispose(), [store]);
  return <NotificationProvider store={store}><DesktopApp adapters={adapters} managementRepairCorePort={managementRepairCorePort} store={store} /></NotificationProvider>;
}

function DesktopApp({ adapters, managementRepairCorePort, store }: AppProps & { readonly store: NotificationStore }): React.JSX.Element {
  const mainRef = useRef<HTMLElement>(null);
  const { route, mountedRoutes, visit, navigate, back, registerLeaveGuard, returnLabel } = useSettingsNavigation(mainRef, store);
  const workflowLibraryPort = useMemo(() => createWorkflowLibraryPort(), []);
  // A refresh signal, not a second copy of the library: any surface that
  // changed stored workflows tells the others to re-read the native projection.
  const [libraryRevision, setLibraryRevision] = useState(0);
  const noteWorkflowLibraryChange = useCallback(
    () => setLibraryRevision((revision) => revision + 1),
    [],
  );
  const layoutPort = useMemo(() => createDesktopLayoutPort(), []);
  const [desktopLayout, setDesktopLayout] = useState<DesktopLayout>({});
  const subagentViewPort = useMemo(
    () => createSubagentViewPreferencePort(),
    [],
  );
  const [subagentView, setSubagentView] = useState<SubagentViewPreference>(
    DEFAULT_SUBAGENT_VIEW,
  );
  // The preference is read once at startup; Settings commits later changes
  // through the same dedicated command and reports them back here.
  useEffect(() => {
    let current = true;
    void subagentViewPort
      .snapshot()
      .then((preference) => {
        if (current) setSubagentView(preference);
      })
      .catch((error) =>
        console.error("Could not load the subagent view preference", error),
      );
    return () => {
      current = false;
    };
  }, [subagentViewPort]);
  const navigation = usePaneWidth(208, 184, 640, desktopLayout.historyPaneWidth);
  const { width: navigationWidth, setWidth: setNavigationWidth } = navigation;
  // The native host restores the frame. The renderer hydrates only separators;
  // initial/default widths must never be written over the saved preferences.
  useEffect(() => {
    let current = true;
    void layoutPort
      .snapshot()
      .then((layout) => {
        if (current) setDesktopLayout(layout);
      })
      .catch((error) => console.error("Could not load desktop layout", error));
    return () => {
      current = false;
    };
  }, [layoutPort]);
  const [collapsed, setCollapsed] = useState(false);
  const [newChatRequest, setNewChatRequest] = useState(0);
  const [newResidentRequest, setNewResidentRequest] = useState(0);
  const [stopAllResidentsRequest, setStopAllResidentsRequest] = useState(0);
  const [historyActionRequest, setHistoryActionRequest] =
    useState<ChatHistoryActionRequest | null>(null);
  const historyActionSequence = useRef(0);
  const [chatRuntimeState, setChatRuntimeState] = useState<{
    readonly snapshot: RuntimeSnapshot;
    readonly stale: boolean;
    readonly pending: boolean;
  } | null>(null);
  // Path actions are scoped to the Chat that owns the rendered conversation, so
  // the screen never has to guess which workspace a path belongs to.
  const selectedChatId = chatRuntimeState?.snapshot.chat.chatId;
  const runPathAction = useMemo<RunPathAction | undefined>(
    () =>
      selectedChatId === undefined
        ? undefined
        : (path, action) =>
            adapters.nativePresentation.pathAction({
              chatId: selectedChatId,
              path,
              action,
            }),
    [adapters, selectedChatId],
  );
  // A Run that finishes while its Chat is not the visible one gets a blinking
  // history marker, and an operating system notification when the window
  // itself is not focused. Opening the Chat clears the marker.
  const chatCompletion = useChatCompletionNotices(
    chatRuntimeState?.snapshot.activeChatIds ?? [],
    selectedChatId,
    (chatId) =>
      chatRuntimeState?.snapshot.history.find(
        (entry) => entry.chatId === chatId,
      )?.title,
    (title, body) => void adapters.nativePresentation.notify(title, body),
  );
  const setNotification = useCallback((request: Extract<NativePresentationRequest, { kind: "notification" }>) => {
    store.publish(`native:${request.title}`, "application", store.nextOccurrence(), {
      summary: request.title, detail: request.body, source: "Aworkit", severity: "info", lifetime: { kind: "transient" },
    });
  }, [store]);
  const [confirmation, setConfirmation] = useState<Extract<
    NativePresentationRequest,
    { kind: "confirmation" }
  > | null>(null);
  const [aboutOpen, setAboutOpen] = useState(false);
  const [documentationOpen, setDocumentationOpen] = useState(false);
  const openNewChat = useCallback(() => {
    navigate("chat", () => setNewChatRequest((request) => request + 1));
  }, [navigate]);
  const requestHistoryAction = useCallback(
    (
      type: ChatHistoryActionRequest["type"],
      targetId: string,
      pinned?: boolean,
    ) => {
      historyActionSequence.current += 1;
      setHistoryActionRequest({
        requestId: historyActionSequence.current,
        type,
        targetId,
        pinned,
      });
    },
    [],
  );
  const updateChatRuntimeState = useCallback(
    (
      snapshot: RuntimeSnapshot,
      state: { readonly stale: boolean; readonly pending: boolean },
    ) => setChatRuntimeState({ snapshot, ...state }),
    [],
  );
  useEffect(() => {
    const shortcut = (event: KeyboardEvent) => {
      if (event.key === "F1") {
        event.preventDefault();
        setDocumentationOpen(true);
        return;
      }
      if (!(event.ctrlKey || event.metaKey) || event.altKey) return;
      const routes: Record<string, Route> = {
        "1": "chat",
        "2": "workflows",
        ",": "settings",
      };
      const next = routes[event.key];
      if (next !== undefined) {
        event.preventDefault();
        navigate(next);
      }
    };
    window.addEventListener("keydown", shortcut);
    return () => window.removeEventListener("keydown", shortcut);
  }, [navigate]);
  useEffect(() => {
    if (!("__TAURI_INTERNALS__" in window)) return;
    let dispose: (() => void) | undefined;
    void import("@tauri-apps/api/event")
      .then(({ listen }) =>
        listen<string>("aworkit:native-menu", ({ payload }) => {
          const actions: Record<string, () => void> = {
            "aworkit.new-chat": openNewChat,
            "aworkit.settings": () => navigate("settings"),
            "aworkit.chat": () => navigate("chat"),
            "aworkit.workflows": () => navigate("workflows"),
            "aworkit.management": () =>
              setNotification({
                kind: "notification",
                title: "Management Chat unavailable",
                body: "Management Chat is unsupported in this rescue build.",
              }),
            "aworkit.documentation": () => setDocumentationOpen(true),
            "aworkit.about": () => setAboutOpen(true),
          };
          actions[payload]?.();
        }),
      )
      .then((unlisten) => {
        dispose = unlisten;
      })
      .catch(() => {
        // Browser and denied-native-event runs keep keyboard navigation.
      });
    return () => dispose?.();
  }, [navigate, openNewChat, setNotification]);
  useEffect(() => {
    const receive = (event: Event) => {
      const request = (event as CustomEvent<NativePresentationRequest>).detail;
      if (request.kind === "notification") setNotification(request);
      else setConfirmation(request);
    };
    window.addEventListener(nativePresentationEvent, receive);
    return () => window.removeEventListener(nativePresentationEvent, receive);
  }, [setNotification]);
  useEffect(() => {
    if (route !== "settings") return;
    const escape = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || event.defaultPrevented || event.isComposing) return;
      if ([...document.querySelectorAll('[role="dialog"], [role="alertdialog"], [role="menu"], [aria-haspopup][aria-expanded="true"]')]
        .some(element => !element.closest("[hidden]"))) return;
      event.preventDefault();
      back();
    };
    window.addEventListener("keydown", escape);
    return () => window.removeEventListener("keydown", escape);
  }, [route, back]);
  return (
    <div
      className="desktop-shell"
      ref={navigation.ref}
      style={{
        gridTemplateColumns: `${collapsed ? 44 : navigationWidth}px 6px minmax(0, 1fr)`,
      }}
    >
      <a className="skip-link" href="#main-surface">
        Skip to main surface
      </a>
      <NavigationPane
        route={route}
        collapsed={collapsed}
        onNavigate={navigate}
        onNewChat={openNewChat}
        newChatDisabledReason={
          chatRuntimeState === null ? "Loading Chats" : null
        }
        onToggleCollapsed={() => setCollapsed((value) => !value)}
        history={chatRuntimeState?.snapshot.history.map(entry => ({ ...entry, busy: chatRuntimeState.snapshot.activeChatIds?.includes(entry.chatId) ?? false }))}
        projects={chatRuntimeState?.snapshot.projects}
        selectedChatId={chatRuntimeState?.snapshot.chat.chatId}
        unreadChatIds={chatCompletion.unreadChatIds}
        historyDisabledReason={
          chatRuntimeState === null
            ? "Loading Chat history"
            : null
        }
        onSelectChat={(chatId) => {
          navigate("chat", () => {
            if (chatId !== chatRuntimeState?.snapshot.chat.chatId) requestHistoryAction("select_chat", chatId);
          });
        }}
        onSetChatPinned={(chatId, pinned) =>
          requestHistoryAction("set_chat_pinned", chatId, pinned)
        }
        onForkChat={(chatId) => {
          navigate("chat", () => requestHistoryAction("fork", chatId));
        }}
        onDeleteChat={(chatId) => {
          const entry = chatRuntimeState?.snapshot.history.find(
            (candidate) => candidate.chatId === chatId,
          );
          void adapters.nativePresentation
            .confirm(
              "Delete Chat?",
              `Delete “${entry?.title ?? "this Chat"}” from Chat history? Its canonical record will be tombstoned and no longer shown.`,
            )
            .then((confirmed) => {
              if (!confirmed) return;
              navigate("chat", () => requestHistoryAction("delete_chat", chatId));
            });
        }}
        onNewResident={() =>
          navigate("chat", () =>
            setNewResidentRequest((request) => request + 1),
          )
        }
        onStopAllResidents={() => {
          void adapters.nativePresentation
            .confirm(
              "Stop all Residents?",
              "Cancel every running Resident pass and pause every Resident. Pending prompts stay in their queues.",
            )
            .then((confirmed) => {
              if (!confirmed) return;
              navigate("chat", () =>
                setStopAllResidentsRequest((request) => request + 1),
              );
            });
        }}
      />
      <PaneSplitter
        value={navigationWidth}
        min={184}
        max={navigation.max}
        onPreview={(width) => {
          const shell = mainRef.current?.parentElement;
          if (shell) shell.style.gridTemplateColumns = `${collapsed ? 44 : width}px 6px minmax(0, 1fr)`;
        }}
        onChange={(width) => {
          setNavigationWidth(width);
          // A finished drag is the settle point; committing per frame would write
          // the document dozens of times for one gesture.
          void layoutPort
            .commit({ historyPaneWidth: width })
            .catch((error) => setNotification({ kind: "notification", title: "Could not save desktop layout", body: String(error) }));
        }}
      />
      <section
        id="main-surface"
        className="main-surface"
        ref={mainRef}
        tabIndex={-1}
      >
        <Suspense
          fallback={<div className="route-loading">Loading surface…</div>}
        >
          {mountedRoutes.has("chat") && (
            <div className="route-surface" data-route="chat" hidden={route !== "chat"}>
              <PathActionProvider run={runPathAction}>
                <ChatWorkspaceScreen
                  active={route === "chat"}
                  onReveal={after => navigate("chat", after)}
                  newChatRequest={newChatRequest}
                  newResidentRequest={newResidentRequest}
                  stopAllResidentsRequest={stopAllResidentsRequest}
                  confirm={(title, body) =>
                    adapters.nativePresentation.confirm(title, body)
                  }
                  notify={(title, body) =>
                    void adapters.nativePresentation.notify(title, body)
                  }
                  historyActionRequest={historyActionRequest}
                  libraryPort={workflowLibraryPort}
                  libraryRevision={libraryRevision}
                  onRuntimeSnapshotChange={updateChatRuntimeState}
                  subagentView={subagentView}
                  pickPath={async (kind, extensions) =>
                    kind === "folder"
                      ? adapters.nativePresentation.pickFolder()
                      : adapters.nativePresentation.pickFile(extensions)
                  }
                  storedInspectorWidth={desktopLayout.inspectorPaneWidth}
                  onInspectorWidthChange={(width) => {
                    void layoutPort
                      .commit({ inspectorPaneWidth: width })
                      .catch((error) => setNotification({ kind: "notification", title: "Could not save desktop layout", body: String(error) }));
                  }}
                />
              </PathActionProvider>
            </div>
          )}
          {mountedRoutes.has("workflows") && (
            <div className="route-surface" data-route="workflows" hidden={route !== "workflows"}>
              <WorkflowEditorScreen
                active={route === "workflows"}
                document={starterWorkflow}
                libraryPort={workflowLibraryPort}
                onLibraryChange={noteWorkflowLibraryChange}
                onOpenSettings={() => navigate("settings")}
              />
            </div>
          )}
          {mountedRoutes.has("settings") && (
            <div className="route-surface" data-route="settings" hidden={route !== "settings"}>
              <SettingsScreen presentation={adapters.nativePresentation} active={route === "settings"} visit={visit} onBack={back} returnLabel={returnLabel} registerLeaveGuard={registerLeaveGuard} subagentViewPort={subagentViewPort} onSubagentViewChange={setSubagentView} />
            </div>
          )}
          {mountedRoutes.has("management") && (
            <div className="route-surface" data-route="management" hidden={route !== "management"}>
              <ManagementScreen
                active={route === "management"}
                confirmDecision={(title, body) =>
                  adapters.nativePresentation.confirm(title, body)
                }
                corePort={managementRepairCorePort}
              />
            </div>
          )}
        </Suspense>
      </section>
      <span className="adapter-status" hidden>
        {adapters.components.name} · {adapters.graph.name} ·{" "}
        {adapters.collections.name}
      </span>
      <DesktopStatusBar store={store} route={route} />
      {confirmation !== null && (
        <ConfirmationDialog
          request={confirmation}
          onDecision={(accepted) => {
            confirmation.resolve(accepted);
            setConfirmation(null);
          }}
        />
      )}
      {documentationOpen && (
        <DocumentationDialog onClose={() => setDocumentationOpen(false)} />
      )}
      {aboutOpen && <AboutDialog onClose={() => setAboutOpen(false)} />}
    </div>
  );
}

function ConfirmationDialog({
  request,
  onDecision,
}: {
  readonly request: Extract<
    NativePresentationRequest,
    { kind: "confirmation" }
  >;
  readonly onDecision: (accepted: boolean) => void;
}): React.JSX.Element {
  const dialogRef = useRef<HTMLElement>(null);
  const confirmRef = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    const previous =
      document.activeElement instanceof HTMLElement
        ? document.activeElement
        : null;
    confirmRef.current?.focus();
    return () => previous?.focus();
  }, []);
  return (
    <div className="dialog-backdrop">
      <section
        aria-labelledby="confirmation-title"
        aria-modal="true"
        className="workbench-dialog"
        ref={dialogRef}
        role="dialog"
        onKeyDown={(event) => {
          if (event.key === "Escape") {
            event.preventDefault();
            onDecision(false);
            return;
          }
          if (event.key !== "Tab") return;
          const controls = Array.from(
            dialogRef.current?.querySelectorAll<HTMLElement>(
              'button:not(:disabled), [href], input:not(:disabled), select:not(:disabled), textarea:not(:disabled), [tabindex]:not([tabindex="-1"])',
            ) ?? [],
          );
          const first = controls[0];
          const last = controls.at(-1);
          if (first === undefined || last === undefined) return;
          if (event.shiftKey && document.activeElement === first) {
            event.preventDefault();
            last.focus();
          } else if (!event.shiftKey && document.activeElement === last) {
            event.preventDefault();
            first.focus();
          }
        }}
      >
        <h2 id="confirmation-title">{request.title}</h2>
        <p>{request.body}</p>
        <div>
          <button type="button" onClick={() => onDecision(false)}>
            Cancel
          </button>
          <button
            className="primary-action"
            ref={confirmRef}
            type="button"
            onClick={() => onDecision(true)}
          >
            Confirm
          </button>
        </div>
      </section>
    </div>
  );
}
