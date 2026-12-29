import { beforeEach, describe, expect, it, vi } from "vitest";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { Settings } from "./Settings";

describe("Settings", () => {
  beforeEach(() => {
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        if (url === "/admin/auth/password" && init?.method === "PATCH") {
          return new Response("{}", { status: 200 });
        }
        return new Response("{}", { status: 404 });
      })
    );
  });

  it("changes_admin_password", async () => {
    render(<Settings />);

    await userEvent.type(screen.getByLabelText("Current password"), "old");
    await userEvent.type(screen.getByLabelText("New password"), "new-secret");
    await userEvent.click(screen.getByRole("button", { name: "Change password" }));

    expect(fetch).toHaveBeenCalledWith(
      "/admin/auth/password",
      expect.objectContaining({
        method: "PATCH",
        body: JSON.stringify({ current_password: "old", new_password: "new-secret" })
      })
    );
    expect(await screen.findByRole("status")).toHaveTextContent("Password changed.");
  });

  it("surfaces_an_error_when_password_change_fails", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => new Response(JSON.stringify({ error: { message: "wrong current password" } }), { status: 400 }))
    );
    render(<Settings />);

    await userEvent.type(screen.getByLabelText("Current password"), "wrong");
    await userEvent.type(screen.getByLabelText("New password"), "new-secret");
    await userEvent.click(screen.getByRole("button", { name: "Change password" }));

    expect(await screen.findByRole("alert")).toHaveTextContent("wrong current password");
  });

  it("does not render integration content", () => {
    render(<Settings />);
    expect(screen.queryByText("Client API access")).not.toBeInTheDocument();
    expect(screen.queryByLabelText("API key for client connections")).not.toBeInTheDocument();
  });
});

describe("Settings image toggle", () => {
  it("loads_and_toggles_images_enabled", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        if (url === "/admin/settings/images" && init?.method === "PATCH") {
          return new Response(String(init.body), { status: 200 });
        }
        if (url === "/admin/settings/images") {
          return new Response(JSON.stringify({ images_enabled: false }), { status: 200 });
        }
        return new Response("{}", { status: 404 });
      })
    );
    render(<Settings />);

    const toggle = screen.getByRole("checkbox", { name: /images\/generations/ });
    await waitFor(() => expect(toggle).toBeEnabled());
    expect(toggle).not.toBeChecked();

    await userEvent.click(toggle);
    expect(fetch).toHaveBeenCalledWith(
      "/admin/settings/images",
      expect.objectContaining({ method: "PATCH", body: JSON.stringify({ images_enabled: true }) })
    );
    expect(await screen.findByRole("status")).toHaveTextContent("Image generation enabled.");
    expect(toggle).toBeChecked();
  });
});

describe("Settings dataset prune", () => {
  const status = {
    enabled: true,
    interval_hours: 24,
    min_age_days: 1,
    keep_original: false,
    running: false,
    last_run: null,
    last_result: null
  };

  it("loads_defaults_and_saves_changes", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        if (url === "/admin/settings/dataset-prune" && init?.method === "PATCH") {
          return new Response(JSON.stringify({ ...status, ...JSON.parse(String(init.body)) }), { status: 200 });
        }
        if (url === "/admin/settings/dataset-prune") {
          return new Response(JSON.stringify(status), { status: 200 });
        }
        return new Response("{}", { status: 404 });
      })
    );
    render(<Settings />);

    const auto = screen.getByRole("checkbox", { name: "Prune automatically" });
    await waitFor(() => expect(auto).toBeEnabled());
    expect(auto).toBeChecked();
    expect(screen.getByLabelText("Run every (hours)")).toHaveValue(24);

    await userEvent.click(auto);
    await userEvent.click(screen.getByRole("button", { name: "Save prune settings" }));

    expect(fetch).toHaveBeenCalledWith(
      "/admin/settings/dataset-prune",
      expect.objectContaining({
        method: "PATCH",
        body: JSON.stringify({ enabled: false, interval_hours: 24, min_age_days: 1, keep_original: false })
      })
    );
    expect(await screen.findByRole("status")).toHaveTextContent("Dataset prune settings saved.");
  });

  it("runs_a_prune_and_shows_the_result", async () => {
    const done = {
      ...status,
      last_run: "2026-10-29T03:00:00Z",
      last_result: {
        files_pruned: 2,
        files_failed: 0,
        records_before: 450,
        records_after: 162,
        bytes_before: 2305585697,
        bytes_after: 1005900000
      }
    };
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        if (url === "/admin/settings/dataset-prune/run" && init?.method === "POST") {
          return new Response(JSON.stringify(done), { status: 200 });
        }
        if (url === "/admin/settings/dataset-prune") {
          return new Response(JSON.stringify(status), { status: 200 });
        }
        return new Response("{}", { status: 404 });
      })
    );
    render(<Settings />);

    const run = screen.getByRole("button", { name: "Prune now" });
    await waitFor(() => expect(run).toBeEnabled());
    await userEvent.click(run);

    expect(await screen.findByText(/2 file\(s\) pruned, 450 → 162 records, 2305\.6 MB → 1005\.9 MB/)).toBeInTheDocument();
  });
});
