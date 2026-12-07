import type { TelegramConfiguration } from "../configuration";
import { useTelegramBot } from "./useTelegramBot";

type TelegramSectionProps = {
  readonly value: TelegramConfiguration;
  /**
   * Applies one edit to the current draft. The update is a function so a
   * verification result cannot overwrite an enabled switch the user changed
   * while the native call was in flight.
   */
  readonly onChange: (
    update: (current: TelegramConfiguration) => TelegramConfiguration,
  ) => void;
  /** Stores one token through the section's version-checked save path. */
  readonly storeToken: (token: string) => Promise<string>;
  /** The Telegram panel is the visible one; only then does it read status. */
  readonly active: boolean;
};

/**
 * Settings → Telegram: the system notification bot.
 *
 * The bot is deliberately one-way. It carries Aworkit notifications, the
 * `notify` tool's messages and the stop notice of a Resident without a bot of
 * its own; a Resident that should answer has its own bot in its panel.
 */
export function TelegramSection({
  value,
  onChange,
  storeToken,
  active,
}: TelegramSectionProps): React.JSX.Element {
  const bot = useTelegramBot({
    botKey: "system",
    initialCredentialRef: value.credentialRef ?? null,
    initialBotUsername: value.botUsername ?? null,
    storeToken,
    onVerified: ({ credentialRef, botUsername }) =>
      onChange((current) => ({ ...current, credentialRef, botUsername })),
    watchStatus: active,
  });
  const verified = bot.credentialRef !== null && bot.botUsername !== null;
  const paired =
    bot.status?.paired ?? value.notificationChatId !== undefined;
  const chatLabel =
    value.notificationChatLabel ?? value.notificationChatId ?? null;

  const pairingTitle =
    bot.credentialRef === null
      ? "Save the bot token first"
      : bot.botUsername === null
        ? "Verify the bot token first"
        : bot.pairing !== null
          ? "A pairing code is already open"
          : "Show a six-digit code to send to this bot from Telegram";

  return (
    <div className="settings-section-stack">
      <h3 id="settings-telegram-heading">Notification bot</h3>
      <p className="settings-field-help">
        One bot sends Aworkit notifications, the stop notice of a Resident
        without a bot of its own, and messages from the chat-agent{" "}
        <code>notify</code> tool. It never reads replies: a Resident that should
        hold a conversation gets its own bot in its panel.
      </p>

      <label className="settings-checkbox" htmlFor="telegram-enabled">
        <input
          checked={value.enabled}
          id="telegram-enabled"
          title="Send Aworkit notifications through this bot and its paired chat"
          type="checkbox"
          onChange={(event) =>
            onChange((current) => ({
              ...current,
              enabled: event.target.checked,
            }))
          }
        />
        Enable Telegram notifications
      </label>
      {value.enabled && !verified && (
        <p className="field-error" role="alert">
          Notifications are on, but no bot token is verified. Nothing can be
          sent until a token is saved, verified and paired with a chat.
        </p>
      )}
      {!value.enabled && (
        <p className="settings-field-help">
          Notifications are off. Nothing is sent even when a bot is verified;
          turn this on and Save configuration.
        </p>
      )}

      <h4>Bot token</h4>
      <label className="settings-field" htmlFor="telegram-bot-token">
        Bot token
        <input
          autoComplete="off"
          id="telegram-bot-token"
          placeholder={
            bot.credentialRef === null
              ? "123456789:AAH…"
              : "Stored — enter a new token to replace it"
          }
          spellCheck={false}
          title="The token @BotFather sent you. It is written to the operating-system credential vault and never shown again."
          type="password"
          value={bot.token}
          onChange={(event) => bot.setToken(event.target.value)}
        />
      </label>
      <p className="settings-field-help">
        The token is write-only. Aworkit stores it in the credential vault and
        never renders a stored token again; this field only ever holds what you
        are typing now.
      </p>
      <div className="section-actions">
        <button
          disabled={bot.busy !== null || bot.token.trim() === ""}
          title={
            bot.token.trim() === ""
              ? "Paste the token from @BotFather first"
              : "Store this token in the operating-system credential vault"
          }
          type="button"
          onClick={() => void bot.saveToken()}
        >
          {bot.busy === "save" ? "Saving…" : "Save token"}
        </button>
        <button
          disabled={bot.busy !== null || bot.credentialRef === null}
          title={
            bot.credentialRef === null
              ? "Save the bot token first"
              : "Call Telegram's getMe and confirm which bot this token belongs to"
          }
          type="button"
          onClick={() => void bot.verify()}
        >
          {bot.busy === "verify" ? "Verifying…" : "Verify"}
        </button>
      </div>

      {bot.credentialRef === null ? (
        <p className="settings-field-help" role="status">
          <strong>Not configured.</strong> No bot token is stored yet. Create a
          bot with @BotFather, paste its token above and press Save token.
        </p>
      ) : (
        <p className="settings-field-help" role="status">
          {bot.botUsername === null ? (
            <>
              <strong>Token stored, not verified.</strong> Press Verify to ask
              Telegram which bot this token belongs to.
            </>
          ) : (
            <>
              <strong>@{bot.botUsername}</strong> is the verified notification
              bot.
            </>
          )}
        </p>
      )}

      <h4>Pairing</h4>
      <p className="settings-field-help">
        Pairing teaches the bot which private chat receives notifications. The
        code is single-use and expires after ten minutes.
      </p>
      <div className="section-actions">
        <button
          disabled={
            bot.busy !== null ||
            bot.credentialRef === null ||
            bot.botUsername === null ||
            bot.pairing !== null
          }
          title={pairingTitle}
          type="button"
          onClick={() => void bot.startPairing()}
        >
          {bot.busy === "pair" ? "Opening…" : "Connect Telegram"}
        </button>
        <button
          disabled={
            bot.busy !== null || !verified || !paired || bot.pairing !== null
          }
          title={
            !verified
              ? "Save and verify a bot token first"
              : !paired
                ? "Pair a chat with Connect Telegram first"
                : "Send one message through the bot to prove the token, the chat and the network work"
          }
          type="button"
          onClick={() => void bot.sendTest()}
        >
          {bot.busy === "test" ? "Sending…" : "Send test message"}
        </button>
      </div>

      {bot.pairing !== null && (
        <section
          aria-label="Telegram pairing code"
          className="settings-section-stack"
        >
          <p className="settings-field-help" role="status">
            <strong>Code {bot.pairing.code}</strong>
          </p>
          <p className="settings-field-help">
            Send{" "}
            <code>
              /start {bot.pairing.code}
            </code>{" "}
            to @{bot.botUsername ?? "the bot"} in Telegram. This page checks
            every two seconds and stops as soon as the message arrives.
          </p>
          <p className="settings-field-help">
            The code expires at{" "}
            {new Date(bot.pairing.expiresAtEpochMs).toLocaleTimeString()}.
          </p>
          <div className="section-actions">
            <button
              title="Stop waiting for the Telegram message; a new code can be requested"
              type="button"
              onClick={bot.cancelPairing}
            >
              Stop waiting
            </button>
          </div>
        </section>
      )}

      <p className="settings-field-help" role="status">
        {paired ? (
          <>
            <strong>Paired</strong> with chat {chatLabel ?? bot.status?.chatId ?? "Telegram"}.
          </>
        ) : (
          <>
            <strong>No chat paired yet.</strong> Connect Telegram and send the
            code from the chat that should receive notifications.
          </>
        )}
      </p>
      {bot.status?.lastError != null && (
        <p className="field-error" role="alert">
          Last Telegram error: {bot.status.lastError}
        </p>
      )}

      {bot.error !== null && (
        <p className="field-error" role="alert">
          {bot.error}
        </p>
      )}
      {bot.notice !== null && (
        <p className="settings-field-help" role="status">
          {bot.notice}
        </p>
      )}
      {bot.token !== "" && bot.credentialRef !== null && (
        <p className="settings-field-help" role="status">
          A new token is typed but not stored. Save token, then Verify, to
          replace @{bot.botUsername ?? "the current bot"}.
        </p>
      )}
    </div>
  );
}
