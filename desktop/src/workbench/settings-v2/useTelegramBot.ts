import { useCallback, useEffect, useState } from "react";
import {
  telegramBotStatus,
  telegramSendTest,
  telegramStartPairing,
  telegramVerifyBot,
  type TelegramBotKey,
  type TelegramBotStatus,
  type TelegramPairingCode,
} from "./telegramPort";

/**
 * One Telegram bot's token, verification, pairing and status, shared by
 * Settings → Telegram and the Resident panel → Telegram group.
 *
 * The hook owns no persisted configuration: it stores a token through the
 * injected `storeToken`, reports a successful `getMe` through `onVerified`, and
 * lets each surface decide where `credentialRef` and `botUsername` belong
 * (the Settings draft, or a `resident_telegram_update`). That keeps the
 * credential path single-sourced while the two surfaces stay honest about
 * their different storage.
 */

export type TelegramBotBusy = "save" | "verify" | "test" | "pair";

export interface TelegramBotVerification {
  readonly credentialRef: string;
  readonly botUsername: string;
}

export interface UseTelegramBotOptions {
  /** `system` for the notification bot, `resident:<chatId>` for one Resident. */
  readonly botKey: TelegramBotKey;
  /** The stored reference this surface already knows, if any. */
  readonly initialCredentialRef: string | null;
  readonly initialBotUsername: string | null;
  /** Stores one token and resolves the credential reference it was given. */
  readonly storeToken: (token: string) => Promise<string>;
  /** Called once Telegram's `getMe` accepted the stored token. */
  readonly onVerified: (verification: TelegramBotVerification) => void;
  /**
   * Reads the bot status once when the surface becomes visible. Pairing always
   * polls every two seconds while its code is shown, whatever this says.
   */
  readonly watchStatus: boolean;
}

export interface TelegramBotController {
  /** The token being typed. Never the stored token: that is never returned. */
  readonly token: string;
  readonly credentialRef: string | null;
  readonly botUsername: string | null;
  readonly busy: TelegramBotBusy | null;
  readonly error: string | null;
  readonly notice: string | null;
  readonly status: TelegramBotStatus | null;
  /** The code shown while pairing is open, or null. */
  readonly pairing: TelegramPairingCode | null;
  setToken: (token: string) => void;
  saveToken: () => Promise<void>;
  verify: () => Promise<void>;
  sendTest: () => Promise<void>;
  startPairing: () => Promise<void>;
  cancelPairing: () => void;
  refreshStatus: () => Promise<TelegramBotStatus | null>;
}

export function useTelegramBot({
  botKey,
  initialCredentialRef,
  initialBotUsername,
  storeToken,
  onVerified,
  watchStatus,
}: UseTelegramBotOptions): TelegramBotController {
  const [token, setTokenState] = useState("");
  const [credentialRef, setCredentialRef] = useState<string | null>(
    initialCredentialRef,
  );
  const [botUsername, setBotUsername] = useState<string | null>(
    initialBotUsername,
  );
  const [busy, setBusy] = useState<TelegramBotBusy | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [status, setStatus] = useState<TelegramBotStatus | null>(null);
  const [pairing, setPairing] = useState<TelegramPairingCode | null>(null);

  // A credential replacement rewrites the saved reference; keep the field's
  // idea of "the stored bot" equal to what the surface now holds.
  useEffect(() => {
    setCredentialRef(initialCredentialRef);
  }, [initialCredentialRef]);
  useEffect(() => {
    setBotUsername(initialBotUsername);
  }, [initialBotUsername]);

  const setToken = useCallback((value: string) => {
    setTokenState(value);
    setError(null);
    setNotice(null);
  }, []);

  const refreshStatus = useCallback(async () => {
    try {
      const next = await telegramBotStatus(botKey);
      setStatus(next);
      return next;
    } catch (failure) {
      setError(failureMessage(failure));
      return null;
    }
  }, [botKey]);

  useEffect(() => {
    if (!watchStatus) return;
    void refreshStatus();
  }, [refreshStatus, watchStatus]);

  // Poll only while a code is on screen, so a closed panel leaves Telegram alone.
  useEffect(() => {
    if (pairing === null) return;
    const timer = window.setInterval(() => {
      void (async () => {
        const next = await refreshStatus();
        if (next?.paired !== true) return;
        setPairing(null);
        setNotice(
          `Connected to chat ${next.chatId ?? "Telegram"}. Messages can flow.`,
        );
      })();
    }, 2_000);
    return () => window.clearInterval(timer);
  }, [pairing, refreshStatus]);

  const saveToken = useCallback(async () => {
    if (busy !== null) return;
    if (token.trim() === "") {
      setError("Enter the bot token from @BotFather first.");
      return;
    }
    setBusy("save");
    setError(null);
    setNotice(null);
    try {
      const reference = await storeToken(token.trim());
      setCredentialRef(reference);
      // The stored token is never rendered again, so the field is cleared.
      setTokenState("");
      setNotice(
        "Token stored in the credential vault. Verify it to confirm the bot.",
      );
    } catch (failure) {
      setError(failureMessage(failure));
    } finally {
      setBusy(null);
    }
  }, [busy, storeToken, token]);

  const verify = useCallback(async () => {
    if (busy !== null) return;
    if (credentialRef === null) {
      setError("Save the bot token before verifying it.");
      return;
    }
    setBusy("verify");
    setError(null);
    setNotice(null);
    try {
      const health = await telegramVerifyBot(credentialRef);
      if (!health.ok) {
        setError(health.error ?? "Telegram did not accept this bot token.");
        return;
      }
      const username = health.username?.trim().replace(/^@/u, "") ?? "";
      if (username === "") {
        setError("Telegram did not report the bot's username.");
        return;
      }
      setBotUsername(username);
      onVerified({ credentialRef, botUsername: username });
      setNotice(`Connected as @${username}.`);
      void refreshStatus();
    } catch (failure) {
      setError(failureMessage(failure));
    } finally {
      setBusy(null);
    }
  }, [busy, credentialRef, onVerified, refreshStatus]);

  const sendTest = useCallback(async () => {
    if (busy !== null) return;
    setBusy("test");
    setError(null);
    setNotice(null);
    try {
      const health = await telegramSendTest();
      if (!health.ok) {
        setError(health.error ?? "Telegram did not accept the test message.");
        return;
      }
      setNotice("Test message sent to the paired chat.");
    } catch (failure) {
      setError(failureMessage(failure));
    } finally {
      setBusy(null);
    }
  }, [busy]);

  const startPairing = useCallback(async () => {
    if (busy !== null) return;
    setBusy("pair");
    setError(null);
    setNotice(null);
    try {
      // The verified reference travels with the request, so pairing never
      // depends on the surrounding Settings draft having been saved.
      const code = await telegramStartPairing(botKey, credentialRef, botUsername);
      setPairing(code);
      void refreshStatus();
    } catch (failure) {
      setError(failureMessage(failure));
    } finally {
      setBusy(null);
    }
  }, [botKey, botUsername, busy, credentialRef, refreshStatus]);

  const cancelPairing = useCallback(() => {
    setPairing(null);
    setNotice(null);
  }, []);

  return {
    token,
    credentialRef,
    botUsername,
    busy,
    error,
    notice,
    status,
    pairing,
    setToken,
    saveToken,
    verify,
    sendTest,
    startPairing,
    cancelPairing,
    refreshStatus,
  };
}

function failureMessage(failure: unknown): string {
  return failure instanceof Error ? failure.message : String(failure);
}
