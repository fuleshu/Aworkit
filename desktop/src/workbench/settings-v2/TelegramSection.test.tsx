// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import type { TelegramConfiguration } from "../configuration";
import { TelegramSection } from "./TelegramSection";
import { telegramVerifyBot } from "./telegramPort";

vi.mock("./telegramPort", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./telegramPort")>();
  return {
    ...actual,
    telegramVerifyBot: vi.fn(),
    telegramSendTest: vi.fn(),
    telegramStartPairing: vi.fn(),
    telegramBotStatus: vi.fn(),
  };
});

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

/** Applies an onChange updater to one Telegram draft, as SettingsScreen does. */
function commit(
  onChange: ReturnType<typeof vi.fn>,
  current: TelegramConfiguration,
): TelegramConfiguration {
  const update = onChange.mock.lastCall?.[0] as
    | ((value: TelegramConfiguration) => TelegramConfiguration)
    | undefined;
  if (update === undefined) throw new Error("onChange was not called");
  return update(current);
}

it("tells the user what to do when no bot token is stored", () => {
  render(
    <TelegramSection
      active={false}
      storeToken={vi.fn()}
      value={{ enabled: false }}
      onChange={vi.fn()}
    />,
  );

  expect(screen.getByText(/Not configured\./)).toBeTruthy();
  expect(screen.getByText(/Create a bot with @BotFather/)).toBeTruthy();
  // Both next steps are disabled with the reason beside them, not silently inert.
  const save = screen.getByRole("button", { name: "Save token" }) as HTMLButtonElement;
  const verify = screen.getByRole("button", { name: "Verify" }) as HTMLButtonElement;
  expect(save.disabled).toBe(true);
  expect(verify.disabled).toBe(true);
  expect(verify.title).toBe("Save the bot token first");
  // Enabled without a bot is called out instead of looking configured.
  cleanup();
  render(
    <TelegramSection
      active={false}
      storeToken={vi.fn()}
      value={{ enabled: true }}
      onChange={vi.fn()}
    />,
  );
  expect(screen.getByRole("alert").textContent).toMatch(
    /Notifications are on, but no bot token is verified/,
  );
});

it("shows Telegram's own reason when verification fails", async () => {
  vi.mocked(telegramVerifyBot).mockResolvedValue({
    ok: false,
    username: null,
    error: "Unauthorized",
  });
  render(
    <TelegramSection
      active={false}
      storeToken={vi.fn()}
      value={{
        enabled: true,
        credentialRef: "credential.telegram",
        botUsername: "triage_bot",
      }}
      onChange={vi.fn()}
    />,
  );

  fireEvent.click(screen.getByRole("button", { name: "Verify" }));

  expect((await screen.findByRole("alert")).textContent).toMatch(
    /Unauthorized/,
  );
  expect(screen.getByText(/@triage_bot/)).toBeTruthy();
});

it("commits the verified reference and username to the draft", async () => {
  vi.mocked(telegramVerifyBot).mockResolvedValue({
    ok: true,
    username: "triage_bot",
    error: null,
  });
  const onChange = vi.fn();
  render(
    <TelegramSection
      active={false}
      storeToken={vi.fn()}
      value={{ enabled: true, credentialRef: "credential.telegram" }}
      onChange={onChange}
    />,
  );

  fireEvent.click(screen.getByRole("button", { name: "Verify" }));

  await waitFor(() => expect(onChange).toHaveBeenCalled());
  expect(
    commit(onChange, { enabled: true, credentialRef: "credential.telegram" }),
  ).toEqual({
    enabled: true,
    credentialRef: "credential.telegram",
    botUsername: "triage_bot",
  });
  expect((await screen.findAllByText(/@triage_bot/)).length).toBeGreaterThan(0);
});
