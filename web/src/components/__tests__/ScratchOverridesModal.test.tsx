// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

import { ScratchOverridesModal } from "../ScratchOverridesModal";

vi.mock("../../lib/api", () => ({
  fetchMachineSettings: vi.fn(),
  getProfileSettings: vi.fn(),
  updateMachineSettings: vi.fn(),
  updateProfileSettings: vi.fn(),
}));

import { fetchMachineSettings, getProfileSettings, updateMachineSettings, updateProfileSettings } from "../../lib/api";

const mockFetchGlobal = fetchMachineSettings as ReturnType<typeof vi.fn>;
const mockFetchProfile = getProfileSettings as ReturnType<typeof vi.fn>;
const mockUpdateGlobal = updateMachineSettings as ReturnType<typeof vi.fn>;
const mockUpdateProfile = updateProfileSettings as ReturnType<typeof vi.fn>;

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

function smartRenameSelect() {
  return screen.getByText("Smart session rename").nextElementSibling as HTMLSelectElement;
}

function saveButton() {
  return screen.getByRole("button", { name: "Save" }) as HTMLButtonElement;
}

function renderModal(onClose: () => void = () => {}) {
  return render(<ScratchOverridesModal profile="work" onClose={onClose} />);
}

describe("ScratchOverridesModal", () => {
  it("saves the selected scope and value via the machine-wide settings API, then closes", async () => {
    mockFetchGlobal.mockResolvedValue({ session: {} });
    mockUpdateGlobal.mockResolvedValue("committed");
    const onClose = vi.fn();
    renderModal(onClose);
    await waitFor(() => expect(smartRenameSelect().value).toBe("inherit"));

    fireEvent.change(smartRenameSelect(), { target: { value: "on" } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));

    await waitFor(() => expect(mockUpdateGlobal).toHaveBeenCalledWith({ session: { scratch_smart_rename: "on" } }));
    await waitFor(() => expect(onClose).toHaveBeenCalled());
    expect(mockUpdateProfile).not.toHaveBeenCalled();
  });

  it("saves through the profile settings API when profile scope is selected", async () => {
    mockFetchGlobal.mockResolvedValue({ session: {} });
    mockFetchProfile.mockResolvedValue({ session: {} });
    mockUpdateProfile.mockResolvedValue("committed");
    const onClose = vi.fn();
    renderModal(onClose);
    await waitFor(() => expect(smartRenameSelect().value).toBe("inherit"));
    fireEvent.click(screen.getByRole("button", { name: "Profile-only" }));
    await waitFor(() => expect(mockFetchProfile).toHaveBeenCalled());

    fireEvent.change(smartRenameSelect(), { target: { value: "off" } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));

    await waitFor(() =>
      expect(mockUpdateProfile).toHaveBeenCalledWith("work", { session: { scratch_smart_rename: "off" } }),
    );
    await waitFor(() => expect(onClose).toHaveBeenCalled());
    expect(mockUpdateGlobal).not.toHaveBeenCalled();
  });

  it("shows the error and stays open when saving fails", async () => {
    mockFetchGlobal.mockResolvedValue({ session: {} });
    mockUpdateGlobal.mockResolvedValue("rejected");
    const onClose = vi.fn();
    renderModal(onClose);
    await waitFor(() => expect(smartRenameSelect().value).toBe("inherit"));

    fireEvent.click(screen.getByRole("button", { name: "Save" }));

    await waitFor(() => expect(screen.getByText("Update failed")).toBeTruthy());
    expect(onClose).not.toHaveBeenCalled();
  });

  it("says the outcome is unconfirmed, not failed, when the server may have saved", async () => {
    mockFetchGlobal.mockResolvedValue({ session: {} });
    mockUpdateGlobal.mockResolvedValue("uncertain");
    const onClose = vi.fn();
    renderModal(onClose);
    await waitFor(() => expect(smartRenameSelect().value).toBe("inherit"));

    fireEvent.click(screen.getByRole("button", { name: "Save" }));

    await waitFor(() => expect(screen.getByText(/Could not confirm the update/)).toBeTruthy());
    expect(screen.queryByText("Update failed")).toBeNull();
    expect(onClose).not.toHaveBeenCalled();
  });

  it("blocks Save and shows an error when the initial load fails, instead of silently defaulting to 'inherit'", async () => {
    mockFetchGlobal.mockResolvedValue(null);
    renderModal();

    await waitFor(() => expect(screen.getByText("Failed to load current setting")).toBeTruthy());
    expect(saveButton().disabled).toBe(true);
    expect(mockUpdateGlobal).not.toHaveBeenCalled();
  });

  it("blocks Save while a scope switch's refetch is still in flight, so it cannot save the old scope's value", async () => {
    mockFetchGlobal.mockResolvedValue({ session: {} });
    let resolveProfileFetch: (v: unknown) => void;
    mockFetchProfile.mockReturnValueOnce(
      new Promise((resolve) => {
        resolveProfileFetch = resolve;
      }),
    );
    renderModal();
    await waitFor(() => expect(smartRenameSelect().value).toBe("inherit"));

    fireEvent.click(screen.getByRole("button", { name: "Profile-only" }));
    expect(saveButton().disabled).toBe(true);

    resolveProfileFetch!({ session: { scratch_smart_rename: "on" } });
    await waitFor(() => expect(smartRenameSelect().value).toBe("on"));
    expect(saveButton().disabled).toBe(false);
  });

  it("guards Enter-to-submit against a load failure, since the select isn't excluded like buttons/inputs are", async () => {
    mockFetchGlobal.mockResolvedValue(null);
    renderModal();
    await waitFor(() => expect(screen.getByText("Failed to load current setting")).toBeTruthy());

    fireEvent.keyDown(smartRenameSelect(), { key: "Enter" });
    expect(mockUpdateGlobal).not.toHaveBeenCalled();
  });

  it(
    "saving an untouched profile with no existing override clears it (null) instead of writing an explicit " +
      "'inherit', which would silently start overriding the global scratch setting",
    async () => {
      mockFetchGlobal.mockResolvedValue({ session: {} });
      mockFetchProfile.mockResolvedValue({ session: {} });
      mockUpdateProfile.mockResolvedValue("committed");
      renderModal();
      fireEvent.click(screen.getByRole("button", { name: "Profile-only" }));
      await waitFor(() => expect(smartRenameSelect().value).toBe("default"));

      fireEvent.click(screen.getByRole("button", { name: "Save" }));

      await waitFor(() =>
        expect(mockUpdateProfile).toHaveBeenCalledWith("work", { session: { scratch_smart_rename: null } }),
      );
    },
  );
});
