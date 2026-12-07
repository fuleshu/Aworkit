import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { ChatHistoryEntry, ChatProjectChoice } from "../chat/types";
import {
  residentRowHint,
  residentSummaryBadge,
  type ResidentChatSummary,
} from "../chat/resident";
import { fitMenuToViewport, type MenuPosition } from "./menuPosition";

export type Route = "chat" | "management" | "workflows" | "settings";
interface NavigationPaneProps {
  readonly route: Route;
  readonly collapsed: boolean;
  readonly onNavigate: (route: Route) => void;
  readonly onNewChat: () => void;
  readonly newChatDisabledReason?: string | null;
  readonly onToggleCollapsed: () => void;
  readonly history?: readonly ChatHistoryEntry[];
  readonly projects?: readonly ChatProjectChoice[];
  readonly selectedChatId?: string | null;
  /** Chats whose Run finished while they were not the visible Chat. */
  readonly unreadChatIds?: ReadonlySet<string>;
  readonly historyDisabledReason?: string | null;
  readonly onSelectChat?: (chatId: string) => void;
  readonly onSetChatPinned?: (chatId: string, pinned: boolean) => void;
  readonly onForkChat?: (chatId: string) => void;
  readonly onDeleteChat?: (chatId: string) => void;
  /** Opens the New Resident dialog in the Chat surface. */
  readonly onNewResident?: () => void;
  /** Cancels every running Resident pass and pauses every Resident. */
  readonly onStopAllResidents?: () => void;
}

interface ProjectHistoryGroup {
  readonly id: string;
  readonly name: string;
  readonly entries: readonly ChatHistoryEntry[];
}

/** A row is a Resident row when the core labelled it or sent its summary. */
export function isResidentEntry(entry: ChatHistoryEntry): boolean {
  return entry.mode === "resident" || entry.resident !== undefined;
}

/** Persistent desktop navigation in the formal-design order. */
export function NavigationPane({
  route,
  collapsed,
  onNavigate,
  onNewChat,
  newChatDisabledReason = null,
  onToggleCollapsed,
  history = [],
  projects = [],
  selectedChatId = null,
  unreadChatIds,
  historyDisabledReason = null,
  onSelectChat,
  onSetChatPinned,
  onForkChat,
  onDeleteChat,
  onNewResident,
  onStopAllResidents,
}: NavigationPaneProps): React.JSX.Element {
  const organized = useMemo(
    () => organizeHistory(history, projects),
    [history, projects],
  );
  return (
    <nav
      className={`navigation-pane ${collapsed ? "collapsed" : ""}`}
      aria-label="Primary navigation"
    >
      <div className="brand-row">
        <span className="brand-mark">A</span>
        {!collapsed && <strong>Aworkit</strong>}
        <button
          aria-label={collapsed ? "Expand navigation" : "Collapse navigation"}
          title={
            collapsed
              ? "Expand navigation"
              : "Collapse navigation to a compact rail"
          }
          type="button"
          onClick={onToggleCollapsed}
        >
          {collapsed ? "›" : "‹"}
        </button>
      </div>
      <button
        className="new-chat"
        aria-label="New Chat"
        disabled={newChatDisabledReason !== null}
        title={newChatDisabledReason ?? "Create a new Chat"}
        type="button"
        onClick={onNewChat}
      >
        <span>＋</span>
        {!collapsed && "New Chat"}
      </button>
      <NavigationButton
        active={route === "workflows"}
        icon="◇"
        label="Workflows"
        collapsed={collapsed}
        onClick={() => onNavigate("workflows")}
      />
      {collapsed ? (
        <NavigationButton
          active={route === "chat"}
          icon="○"
          label="Chat history"
          collapsed
          onClick={() => onNavigate("chat")}
        />
      ) : (
        <div className="navigation-history" aria-label="Chat history">
          {
            // The Chat route itself is never gated by history changes: the gated
            // reasons (pending or stale projection, unresolved recovery) are
            // resolved from inside the Chat surface, so the user must always be
            // able to reach it. History rows below stay fenced because selecting
            // another Chat is a canonical mutation.
          }
          <div className="nav-group">
            <p className="nav-section-label">CHAT</p>
            <NavigationButton
              active={route === "chat"}
              icon="○"
              label="Chat"
              collapsed={false}
              onClick={() => onNavigate("chat")}
            />
          </div>
          {organized.pinned.length > 0 && (
            <HistorySection
              label="PINNED"
              entries={organized.pinned}
              route={route}
              selectedChatId={selectedChatId}
              unreadChatIds={unreadChatIds}
              disabledReason={historyDisabledReason}
              onSelectChat={onSelectChat}
              onSetChatPinned={onSetChatPinned}
              onForkChat={onForkChat}
              onDeleteChat={onDeleteChat}
            />
          )}
          {organized.projects.map((group) => (
            <details className="history-project" key={group.id} open>
              <summary title={`Show or hide Chats for ${group.name}`}>
                <span aria-hidden="true">▱</span>
                <span>{group.name}</span>
              </summary>
              <div className="history-project-entries">
                {group.entries.map((entry) => (
                  <ChatHistoryRow
                    key={entry.chatId}
                    entry={entry}
                    active={route === "chat" && selectedChatId === entry.chatId}
                    unread={unreadChatIds?.has(entry.chatId) ?? false}
                    disabledReason={historyDisabledReason}
                    onSelectChat={onSelectChat}
                    onSetChatPinned={onSetChatPinned}
                    onForkChat={onForkChat}
                    onDeleteChat={onDeleteChat}
                  />
                ))}
              </div>
            </details>
          ))}
          {organized.standalone.length > 0 && (
            <HistorySection
              label="CHATS"
              entries={organized.standalone}
              route={route}
              selectedChatId={selectedChatId}
              unreadChatIds={unreadChatIds}
              disabledReason={historyDisabledReason}
              onSelectChat={onSelectChat}
              onSetChatPinned={onSetChatPinned}
              onForkChat={onForkChat}
              onDeleteChat={onDeleteChat}
            />
          )}
          {organized.chatsEmpty && (
            <p className="nav-section-label">No saved Chats yet</p>
          )}
          <section aria-label="residents" className="history-section">
            <div className="resident-group-heading">
              <p className="nav-section-label">RESIDENTS</p>
              <button
                aria-label="New Resident"
                className="resident-group-action"
                disabled={
                  historyDisabledReason !== null ||
                  onNewResident === undefined
                }
                title={
                  historyDisabledReason ??
                  "Create a Resident that wakes on its own trigger"
                }
                type="button"
                onClick={onNewResident}
              >
                ＋
              </button>
              <button
                aria-label="Stop all Residents"
                className="resident-group-action"
                disabled={
                  historyDisabledReason !== null ||
                  onStopAllResidents === undefined ||
                  organized.residents.length === 0
                }
                title={
                  historyDisabledReason ??
                  "Cancel every running Resident pass and pause every Resident"
                }
                type="button"
                onClick={onStopAllResidents}
              >
                ■
              </button>
            </div>
            {organized.residents.map((entry) => (
              <ResidentHistoryRow
                key={entry.chatId}
                entry={entry}
                active={route === "chat" && selectedChatId === entry.chatId}
                disabledReason={historyDisabledReason}
                onSelectChat={onSelectChat}
              />
            ))}
            {organized.residents.length === 0 && (
              <p className="resident-empty">No Residents yet</p>
            )}
          </section>
        </div>
      )}
      <div className="navigation-footer">
        <NavigationButton
          active={route === "settings"}
          icon="⚙"
          label="Settings"
          collapsed={collapsed}
          onClick={() => onNavigate("settings")}
        />
      </div>
    </nav>
  );
}

function HistorySection({
  label,
  entries,
  route,
  selectedChatId,
  unreadChatIds,
  disabledReason,
  onSelectChat,
  onSetChatPinned,
  onForkChat,
  onDeleteChat,
}: {
  readonly label: string;
  readonly entries: readonly ChatHistoryEntry[];
  readonly route: Route;
  readonly selectedChatId: string | null;
  readonly unreadChatIds?: ReadonlySet<string>;
  readonly disabledReason: string | null;
  readonly onSelectChat?: (chatId: string) => void;
  readonly onSetChatPinned?: (chatId: string, pinned: boolean) => void;
  readonly onForkChat?: (chatId: string) => void;
  readonly onDeleteChat?: (chatId: string) => void;
}): React.JSX.Element {
  return (
    <section className="history-section" aria-label={label.toLowerCase()}>
      <p className="nav-section-label">{label}</p>
      {entries.map((entry) => (
        <ChatHistoryRow
          key={entry.chatId}
          entry={entry}
          active={route === "chat" && selectedChatId === entry.chatId}
          unread={unreadChatIds?.has(entry.chatId) ?? false}
          disabledReason={disabledReason}
          onSelectChat={onSelectChat}
          onSetChatPinned={onSetChatPinned}
          onForkChat={onForkChat}
          onDeleteChat={onDeleteChat}
        />
      ))}
    </section>
  );
}

function ChatHistoryRow({
  entry,
  active,
  unread,
  disabledReason,
  onSelectChat,
  onSetChatPinned,
  onForkChat,
  onDeleteChat,
}: {
  readonly entry: ChatHistoryEntry;
  readonly active: boolean;
  readonly unread: boolean;
  readonly disabledReason: string | null;
  readonly onSelectChat?: (chatId: string) => void;
  readonly onSetChatPinned?: (chatId: string, pinned: boolean) => void;
  readonly onForkChat?: (chatId: string) => void;
  readonly onDeleteChat?: (chatId: string) => void;
}): React.JSX.Element {
  const [menuPosition, setMenuPosition] = useState<MenuPosition | null>(null);
  const actionsRef = useRef<HTMLDivElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const menuOpen = menuPosition !== null;
  const disabled = disabledReason !== null || onSelectChat === undefined;
  useEffect(() => {
    if (!menuOpen) return;
    const close = (event: PointerEvent) => {
      if (!actionsRef.current?.contains(event.target as Node))
        setMenuPosition(null);
    };
    const closeForViewportChange = () => setMenuPosition(null);
    window.addEventListener("pointerdown", close);
    window.addEventListener("resize", closeForViewportChange);
    window.addEventListener("scroll", closeForViewportChange, true);
    return () => {
      window.removeEventListener("pointerdown", close);
      window.removeEventListener("resize", closeForViewportChange);
      window.removeEventListener("scroll", closeForViewportChange, true);
    };
  }, [menuOpen]);
  useLayoutEffect(() => {
    if (menuPosition === null || menuRef.current === null) return;
    const bounds = menuRef.current.getBoundingClientRect();
    const fitted = fitMenuToViewport(menuPosition, bounds.width, bounds.height);
    if (
      fitted.left !== menuPosition.left ||
      fitted.top !== menuPosition.top
    ) {
      setMenuPosition(fitted);
    }
  }, [menuPosition]);
  const invoke = (action: () => void) => {
    setMenuPosition(null);
    action();
  };
  return (
    <div
      className={`chat-history-row ${active ? "active" : ""}`}
      data-chat-id={entry.chatId}
    >
      <button
        aria-current={active ? "page" : undefined}
        className="chat-history-link"
        disabled={disabled}
        title={disabledReason ?? `Open ${entry.title}`}
        type="button"
        onClick={() => onSelectChat?.(entry.chatId)}
        onContextMenu={(event) => {
          event.preventDefault();
          if (disabledReason === null) {
            setMenuPosition(
              fitMenuToViewport(
                { left: event.clientX, top: event.clientY },
                126,
                90,
              ),
            );
          }
        }}
      >
        {entry.busy
          ? <span className="chat-busy-icon" role="img" aria-label="Running" title="Running" />
          : unread
            ? <span className="chat-unread-icon" role="img" aria-label="New reply" title="A reply finished while this Chat was not open" />
            : <span className="nav-icon" aria-hidden="true">○</span>}
        <span>{entry.title}</span>
      </button>
      <div className="chat-history-actions" ref={actionsRef}>
        <button
          aria-expanded={menuOpen}
          aria-haspopup="menu"
          aria-label={`Actions for ${entry.title}`}
          className="chat-history-more"
          disabled={disabledReason !== null}
          title={disabledReason ?? `Chat actions for ${entry.title}`}
          type="button"
          onClick={(event) => {
            if (menuOpen) {
              setMenuPosition(null);
              return;
            }
            const bounds = event.currentTarget.getBoundingClientRect();
            setMenuPosition(
              fitMenuToViewport(
                { left: bounds.right - 126, top: bounds.bottom + 2 },
                126,
                90,
              ),
            );
          }}
        >
          ⋯
        </button>
        {menuOpen && (
          <div
            className="chat-history-menu"
            ref={menuRef}
            role="menu"
            style={{ left: menuPosition.left, top: menuPosition.top }}
            onKeyDown={(event) => {
              if (event.key === "Escape") setMenuPosition(null);
            }}
          >
            <button
              role="menuitem"
              title={entry.pinned ? "Move this Chat back into its history group" : "Keep this Chat in the Pinned section"}
              type="button"
              onClick={() => invoke(() => onSetChatPinned?.(entry.chatId, !entry.pinned))}
            >
              {entry.pinned ? "Unpin" : "Pin"}
            </button>
            <button
              role="menuitem"
              title="Create a new Chat with this conversation as its parent"
              disabled={entry.busy}
              type="button"
              onClick={() => invoke(() => onForkChat?.(entry.chatId))}
            >
              Fork
            </button>
            <button
              className="danger-menu-item"
              role="menuitem"
              title="Delete this Chat from history"
              disabled={entry.busy}
              type="button"
              onClick={() => invoke(() => onDeleteChat?.(entry.chatId))}
            >
              Delete
            </button>
          </div>
        )}
      </div>
    </div>
  );
}

/**
 * One Resident row: title, compact state badge and the one-line hint that says
 * what happens next. It never offers Fork or Pin: those belong to an ordinary
 * Chat's history, and a Resident's Delete lives in its workspace header.
 */
function ResidentHistoryRow({
  entry,
  active,
  disabledReason,
  onSelectChat,
}: {
  readonly entry: ChatHistoryEntry;
  readonly active: boolean;
  readonly disabledReason: string | null;
  readonly onSelectChat?: (chatId: string) => void;
}): React.JSX.Element {
  const summary: ResidentChatSummary | undefined = entry.resident;
  const badge = summary === undefined ? null : residentSummaryBadge(summary);
  const hint = summary === undefined ? null : residentRowHint(summary);
  const disabled = disabledReason !== null || onSelectChat === undefined;
  return (
    <div
      className={`resident-row ${active ? "active" : ""}`}
      data-chat-id={entry.chatId}
    >
      <button
        aria-current={active ? "page" : undefined}
        className="chat-history-link"
        disabled={disabled}
        title={disabledReason ?? `Open ${entry.title}`}
        type="button"
        onClick={() => onSelectChat?.(entry.chatId)}
      >
        <span className="resident-row-title">
          <span>{entry.title}</span>
          {badge !== null && (
            <span
              className={`resident-badge tone-${badge.tone}${badge.outline ? " outline" : ""}`}
              title={`Resident is ${badge.label.toLowerCase()}`}
            >
              {badge.label}
            </span>
          )}
        </span>
        <span className="resident-row-hint">
          {hint ?? (entry.busy ? "Pass running" : "Resident")}
        </span>
      </button>
    </div>
  );
}

function organizeHistory(
  history: readonly ChatHistoryEntry[],
  projects: readonly ChatProjectChoice[],
): {
  readonly pinned: readonly ChatHistoryEntry[];
  readonly projects: readonly ProjectHistoryGroup[];
  readonly standalone: readonly ChatHistoryEntry[];
  readonly residents: readonly ChatHistoryEntry[];
  /** No ordinary Chat is listed, so the empty history line is honest. */
  readonly chatsEmpty: boolean;
} {
  const residents = history.filter(isResidentEntry);
  const chats = history.filter((entry) => !isResidentEntry(entry));
  const pinned = chats.filter((entry) => entry.pinned);
  const ordinary = chats.filter((entry) => !entry.pinned);
  const projectNames = new Map(projects.map((project) => [project.projectId, project.name]));
  const grouped = new Map<string, ChatHistoryEntry[]>();
  for (const entry of ordinary) {
    if (entry.projectId === null) continue;
    const existing = grouped.get(entry.projectId) ?? [];
    existing.push(entry);
    grouped.set(entry.projectId, existing);
  }
  const projectGroups = [...grouped.entries()]
    .map(([id, entries]) => ({
      id,
      name: projectNames.get(id) ?? entries[0]?.projectName ?? "Unavailable project",
      entries,
    }))
    .sort((left, right) => left.name.localeCompare(right.name));
  return {
    pinned,
    projects: projectGroups,
    standalone: ordinary.filter((entry) => entry.projectId === null),
    residents,
    chatsEmpty: chats.length === 0,
  };
}

function NavigationButton({
  active,
  icon,
  label,
  collapsed,
  disabled,
  disabledTitle,
  nested,
  strong,
  onClick,
}: {
  readonly active: boolean;
  readonly icon: string;
  readonly label: string;
  readonly collapsed: boolean;
  readonly disabled?: boolean;
  readonly disabledTitle?: string;
  readonly nested?: boolean;
  readonly strong?: boolean;
  readonly onClick?: () => void;
}): React.JSX.Element {
  return (
    <button
      aria-current={active ? "page" : undefined}
      className={`${nested ? "nested" : ""} ${strong ? "strong" : ""}`}
      disabled={disabled || onClick === undefined}
      title={
        collapsed
          ? label
          : disabled
            ? (disabledTitle ?? `${label} is unsupported in this build`)
            : label
      }
      type="button"
      onClick={onClick}
    >
      <span className="nav-icon">{icon}</span>
      {!collapsed && <span>{label}</span>}
    </button>
  );
}
