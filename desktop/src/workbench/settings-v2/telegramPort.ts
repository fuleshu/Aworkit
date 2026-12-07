import { invoke } from "@tauri-apps/api/core";
import { z } from "zod";
import {
  nextSettingsV2CommandId,
  type SettingsV2CorePort,
} from "../settingsV2Port";

/**
 * The native Telegram surface, shared by Settings and the Resident panel.
 *
 * Every answer is validated here before a component can trust it: the two
 * surfaces state the same facts, so they must read the same shape. Bot tokens
 * never cross this boundary — only an opaque credential reference does.
 */

/** One answer to "is this stored bot token usable". */
export const telegramBotHealthSchema = z
  .object({
    ok: z.boolean(),
    username: z.string().nullable(),
    error: z.string().nullable(),
  })
  .strict();

/** A pairing code with the moment it stops working. */
export const telegramPairingCodeSchema = z
  .object({
    code: z.string().min(1),
    expiresAtEpochMs: z.number().int(),
  })
  .strict();

/** What the core can say about one bot without reading its token. */
export const telegramBotStatusSchema = z
  .object({
    paired: z.boolean(),
    chatId: z.string().nullable(),
    botUsername: z.string().nullable(),
    lastError: z.string().nullable(),
  })
  .strict();

export type TelegramBotHealth = z.infer<typeof telegramBotHealthSchema>;
export type TelegramPairingCode = z.infer<typeof telegramPairingCodeSchema>;
export type TelegramBotStatus = z.infer<typeof telegramBotStatusSchema>;

/** The system bot, or one Resident's own bot. */
export type TelegramBotKey = "system" | `resident:${string}`;

const PREVIEW_ERROR =
  "Telegram requires the native desktop runtime; the browser Preview sent no request.";

function nativeRuntimeAvailable(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

/** Asks Telegram's `getMe` about one stored token. Reads only; never saves. */
export async function telegramVerifyBot(
  credentialRef: string,
): Promise<TelegramBotHealth> {
  if (!nativeRuntimeAvailable())
    return { ok: false, username: null, error: PREVIEW_ERROR };
  return telegramBotHealthSchema.parse(
    await invoke("telegram_verify_bot", { request: { credentialRef } }),
  );
}

/** Sends one message through the system bot and its paired chat. */
export async function telegramSendTest(): Promise<TelegramBotHealth> {
  if (!nativeRuntimeAvailable())
    return { ok: false, username: null, error: PREVIEW_ERROR };
  return telegramBotHealthSchema.parse(await invoke("telegram_send_test"));
}

/** Opens a pairing window for one bot. */
export async function telegramStartPairing(
  botKey: TelegramBotKey,
  credentialRef?: string | null,
  botUsername?: string | null,
): Promise<TelegramPairingCode> {
  if (!nativeRuntimeAvailable()) throw new Error(PREVIEW_ERROR);
  return telegramPairingCodeSchema.parse(
    await invoke("telegram_start_pairing", {
      request: {
        botKey,
        ...(credentialRef ? { credentialRef } : {}),
        ...(botUsername ? { botUsername } : {}),
      },
    }),
  );
}

/** Reads what one bot is paired with, or its last transport failure. */
export async function telegramBotStatus(
  botKey: TelegramBotKey,
): Promise<TelegramBotStatus> {
  if (!nativeRuntimeAvailable())
    return {
      paired: false,
      chatId: null,
      botUsername: null,
      // "Not paired" is the honest Preview state; pressing an action states
      // that the native runtime is required, without a standing false error.
      lastError: null,
    };
  return telegramBotStatusSchema.parse(
    await invoke("telegram_bot_status", { botKey }),
  );
}

/**
 * Stores one bot token in the operating-system credential vault and resolves
 * the opaque reference the vault assigned.
 *
 * The token is write-only: it goes into the credential command, and every
 * later step names the reference instead. Settings routes this through its
 * version-checked save path; the Resident panel calls it directly with the
 * shared settings port.
 */
export async function storeTelegramBotToken(
  port: SettingsV2CorePort,
  label: string,
  token: string,
): Promise<string> {
  const trimmed = token.trim();
  if (trimmed === "") throw new Error("Enter the bot token from @BotFather first.");
  const snapshot = await port.snapshot();
  const receipt = await port.storeCredential({
    commandId: nextSettingsV2CommandId(),
    expectedVersion: snapshot.version,
    replaceCredentialRef: null,
    label,
    kind: "telegram_bot",
    boundProviderId: null,
    boundEndpoint: null,
    fields: { token: trimmed },
  });
  if (!receipt.accepted)
    throw new Error(
      receipt.reason ?? "The trusted core refused to store the Telegram bot token.",
    );
  return receipt.credentialMutation.freshCredentialRef;
}
