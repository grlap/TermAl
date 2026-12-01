import { beforeAll, describe, expect, it } from "vitest";

describe("node-only unit test setup", () => {
  it("runs without DOM globals or jest-dom matchers", () => {
    expect(typeof document).toBe("undefined");
    expect(typeof window).toBe("undefined");
    expect("toBeInTheDocument" in expect(null)).toBe(false);
  });

  it("provides crypto.randomUUID", () => {
    expect(typeof globalThis.crypto?.randomUUID).toBe("function");
    const first = globalThis.crypto.randomUUID();
    const second = globalThis.crypto.randomUUID();
    expect(first.length).toBeGreaterThan(0);
    expect(first).not.toBe(second);
  });

  describe.each([
    ["localStorage", () => globalThis.localStorage],
    ["sessionStorage", () => globalThis.sessionStorage],
  ] as const)("%s in-memory shim", (key, getStorage) => {
    it("supports standard Storage methods, named properties, and deletion", () => {
      const storage = getStorage();
      const descriptor = Object.getOwnPropertyDescriptor(globalThis, key);
      expect(descriptor).toMatchObject({ configurable: true, writable: true });

      storage.setItem("unitKey", "unitValue");
      expect(storage.length).toBe(1);
      expect(storage.getItem("unitKey")).toBe("unitValue");
      expect(storage.key(0)).toBe("unitKey");
      expect(storage.unitKey).toBe("unitValue");
      expect("unitKey" in storage).toBe(true);
      expect(Object.keys(storage)).toEqual(["unitKey"]);

      delete storage.unitKey;
      expect(storage.length).toBe(0);
      expect(storage.getItem("unitKey")).toBeNull();
      expect("unitKey" in storage).toBe(false);
    });

    describe("beforeEach reset hook", () => {
      beforeAll(() => {
        getStorage().setItem("persistedAcrossTestsProbe", "should-reset");
      });

      it("resets storage before each test independently of execution order", () => {
        const storage = getStorage();
        expect(storage.length).toBe(0);
        expect(storage.getItem("persistedAcrossTestsProbe")).toBeNull();
      });
    });
  });
});
