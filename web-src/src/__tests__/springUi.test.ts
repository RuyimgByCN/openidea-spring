import { readFileSync } from "node:fs";
import path from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";
import { BridgeClient, filterEndpoints, layoutBeanGraph, selectGraphSubset } from "../bridge";
import { clampSplitRatio } from "../components/BeansTab";
import { getStrings } from "../i18n";
import { DEMO_SNAPSHOT, type BeanGraphEdge, type BeanItem, type InitPayload } from "../types";

function createHostedClient(postMessage?: (raw: string) => void) {
  const sent: string[] = [];
  let incoming: ((raw: string) => void) | null = null;
  const client = new BridgeClient({
    postMessage: postMessage ?? ((raw) => sent.push(raw)),
    onMessage: (fn) => {
      incoming = fn;
    },
  });
  return {
    client,
    sent,
    emit: (msg: unknown) => incoming!(JSON.stringify(msg)),
    emitRaw: (raw: string) => incoming!(raw),
  };
}

afterEach(() => {
  vi.useRealTimers();
});

describe("Spring WebView BridgeClient & helpers", () => {
  it("completes ready -> init handshake and rpc roundtrip", async () => {
    const sent: string[] = [];
    let pushToClient: ((raw: string) => void) | null = null;

    const client = new BridgeClient({
      postMessage: (raw) => sent.push(raw),
      onMessage: (fn) => {
        pushToClient = fn;
      },
    });

    const initPromise = client.requestInit(1000);
    expect(JSON.parse(sent[0])).toEqual({ op: "ready" });
    pushToClient!(
      JSON.stringify({
        op: "init",
        locale: "zh-CN",
        pending: { tab: "endpoints" },
        snapshot: DEMO_SNAPSHOT,
      }),
    );

    const init = await initPromise;
    expect(init.locale).toBe("zh-CN");
    expect(init.pending?.tab).toBe("endpoints");

    const rpcPromise = client.rpc<{ valid: boolean }>("spel.validate", {
      expression: "#{1 + 1}",
    });
    const reqMsg = JSON.parse(sent[1]);
    expect(reqMsg.op).toBe("rpc");
    expect(reqMsg.method).toBe("spel.validate");

    pushToClient!(
      JSON.stringify({
        op: "rpc-result",
        id: reqMsg.id,
        ok: true,
        data: { valid: true },
      }),
    );
    await expect(rpcPromise).resolves.toEqual({ valid: true });
  });

  it("rejects hosted init timeout without resolving demo data and cleans its timer", async () => {
    vi.useFakeTimers();
    const { client } = createHostedClient();

    const initPromise = client.requestInit(1000);
    const rejection = expect(initPromise).rejects.toThrow("Init timeout");
    await vi.advanceTimersByTimeAsync(1000);

    await rejection;
    expect(vi.getTimerCount()).toBe(0);
  });

  it("delivers a real init that arrives after the request timeout", async () => {
    vi.useFakeTimers();
    const { client, emit } = createHostedClient();
    const received: InitPayload[] = [];
    client.onPush((msg) => {
      if (msg.op === "init") received.push(msg as unknown as InitPayload);
    });

    const initPromise = client.requestInit(1000);
    const rejection = expect(initPromise).rejects.toThrow("Init timeout");
    await vi.advanceTimersByTimeAsync(1000);
    await rejection;

    const lateSnapshot = { ...DEMO_SNAPSHOT, projectRoot: "/real/project", beans: [] };
    emit({ op: "init", locale: "zh-CN", pending: null, snapshot: lateSnapshot });

    expect(received).toHaveLength(1);
    expect(received[0].snapshot.projectRoot).toBe("/real/project");
    expect(received[0].locale).toBe("zh-CN");
  });

  it("keeps demo data in standalone preview only", async () => {
    const client = new BridgeClient(null);

    await expect(client.requestInit(0)).resolves.toEqual({
      op: "init",
      locale: "en",
      pending: null,
      snapshot: DEMO_SNAPSHOT,
    });
    expect(client.isHosted).toBe(false);
  });

  it("cleans a failed postMessage request without affecting another RPC", async () => {
    vi.useFakeTimers();
    const sent: string[] = [];
    const { client, emit } = createHostedClient((raw) => {
      const msg = JSON.parse(raw) as { method?: string };
      if (msg.method === "explode") throw new Error("post failed");
      sent.push(raw);
    });

    const failed = client.rpc("explode", {}, 1000);
    const rejection = expect(failed).rejects.toThrow("post failed");
    const healthy = client.rpc("healthy", {}, 1000);
    await rejection;
    expect(vi.getTimerCount()).toBe(1);

    const request = JSON.parse(sent[0]) as { id: number };
    emit({ op: "rpc-result", id: request.id, ok: true, data: "ok" });
    await expect(healthy).resolves.toBe("ok");
    expect(vi.getTimerCount()).toBe(0);
  });

  it("cleans init listeners and timers when posting ready fails", async () => {
    vi.useFakeTimers();
    const { client } = createHostedClient(() => {
      throw new Error("ready failed");
    });

    await expect(client.requestInit(1000)).rejects.toThrow("ready failed");
    expect(vi.getTimerCount()).toBe(0);
  });

  it("ignores late RPC results after timeout and preserves other requests", async () => {
    vi.useFakeTimers();
    const { client, sent, emit } = createHostedClient();
    const timedOut = client.rpc("slow", {}, 50);
    const rejection = expect(timedOut).rejects.toThrow("RPC timeout: slow");
    const healthy = client.rpc("healthy", {}, 1000);

    await vi.advanceTimersByTimeAsync(50);
    await rejection;
    const [slowRequest, healthyRequest] = sent.map((raw) => JSON.parse(raw) as { id: number });
    emit({ op: "rpc-result", id: slowRequest.id, ok: true, data: "too late" });
    expect(vi.getTimerCount()).toBe(1);

    emit({ op: "rpc-result", id: healthyRequest.id, ok: true, data: "ok" });
    await expect(healthy).resolves.toBe("ok");
    expect(vi.getTimerCount()).toBe(0);
  });

  it("cleans serialization failures and ignores malformed incoming JSON", async () => {
    vi.useFakeTimers();
    const { client, sent, emit, emitRaw } = createHostedClient();
    const cyclic: Record<string, unknown> = {};
    cyclic.self = cyclic;

    const invalid = client.rpc("invalid", cyclic, 1000);
    const rejection = expect(invalid).rejects.toThrow();
    const healthy = client.rpc("healthy", {}, 1000);
    await rejection;
    expect(vi.getTimerCount()).toBe(1);

    emitRaw("{not-json");
    const request = JSON.parse(sent[0]) as { id: number };
    emit({ op: "rpc-result", id: request.id, ok: true, data: "ok" });
    await expect(healthy).resolves.toBe("ok");
    expect(vi.getTimerCount()).toBe(0);
  });

  it("computes layered DAG coordinates and flags circular dependency nodes", () => {
    const beans: BeanItem[] = [
      { ...DEMO_SNAPSHOT.beans[1], id: "A", className: "AlphaService", stereotype: "service" },
      { ...DEMO_SNAPSHOT.beans[2], id: "B", className: "BetaService", stereotype: "service" },
      { ...DEMO_SNAPSHOT.beans[3], id: "C", className: "GammaRepo", stereotype: "repository" },
    ];
    const edges: BeanGraphEdge[] = [
      { fromId: "A", toId: "B", label: "beta", isCycle: true },
      { fromId: "B", toId: "A", label: "alpha", isCycle: true },
      { fromId: "B", toId: "C", label: "gamma", isCycle: false },
    ];
    const layout = layoutBeanGraph(beans, edges, [["A", "B"]]);
    expect(layout.nodes.length).toBe(3);
    expect(layout.nodes.find((n) => n.bean.id === "A")?.inCycle).toBe(true);
    expect(layout.nodes.find((n) => n.bean.id === "C")?.inCycle).toBe(false);
    expect(layout.edges.length).toBe(3);
  });

  it("filters endpoints by framework, method, and text search", () => {
    const wf = filterEndpoints(DEMO_SNAPSHOT.endpoints, {
      query: "stream",
      method: "GET",
      framework: "webFlux",
      conflictsOnly: false,
      runtimeOnly: false,
    });
    expect(wf.length).toBe(1);
    expect(wf[0].fullPath).toBe("/stream/events");
  });

  it("returns bilingual UI strings for EN and zh-CN", () => {
    expect(getStrings("en").tabs.beans).toBe("Beans & Graph");
    expect(getStrings("zh-CN").tabs.beans).toBe("Bean 与依赖图");
  });

  it("reserves host corner-inset in header CSS and docks Spring view at left-bottom by default", () => {
    const css = readFileSync(path.resolve(import.meta.dirname, "../styles.css"), "utf8");
    const headerBlock = css.match(/\.sp-header\s*\{[^}]*\}/)?.[0] ?? "";
    expect(headerBlock).toContain("--openidea-corner-inset-width");
    expect(headerBlock).toContain("--openidea-corner-inset-height");
    expect(headerBlock).toContain("flex-wrap: wrap");

    const manifest = readFileSync(path.resolve(import.meta.dirname, "../../../plugin.toml"), "utf8");
    const springViewBlock = manifest.match(/\[\[contributes\.views\]\]\s*id\s*=\s*"spring"[\s\S]*?(?=\[\[|$)/)?.[0] ?? "";
    expect(springViewBlock).toContain('location = "left"');
    expect(springViewBlock).toContain("secondary = true");
  });

  it("caps large bean graphs to a focused neighborhood preserving neighbors and cycles", () => {
    const beans: BeanItem[] = Array.from({ length: 220 }, (_, i) => ({
      ...DEMO_SNAPSHOT.beans[0],
      id: `B${i}`,
      name: `bean${i}`,
      className: `Bean${i}`,
      classFqn: `com.example.Bean${i}`,
    }));
    const edges: BeanGraphEdge[] = [
      { fromId: "B50", toId: "B199", label: "dep", isCycle: false },
      { fromId: "B180", toId: "B50", label: "caller", isCycle: false },
      { fromId: "B210", toId: "B211", label: "cyc", isCycle: true },
    ];
    const subset = selectGraphSubset(beans, edges, [["B210", "B211"]], "B50", 80);
    expect(subset.truncated).toBe(true);
    expect(subset.totalCount).toBe(220);
    expect(subset.beans.length).toBe(80);
    const ids = new Set(subset.beans.map((b) => b.id));
    expect(ids.has("B50")).toBe(true);
    expect(ids.has("B199")).toBe(true);
    expect(ids.has("B180")).toBe(true);
    expect(ids.has("B210")).toBe(true);
    expect(ids.has("B211")).toBe(true);
  });

  it("clamps resizable BeansTab split ratios and uses full-height flex layout", () => {
    expect(clampSplitRatio(0.1, 0.2, 0.8)).toBe(0.2);
    expect(clampSplitRatio(0.95, 0.2, 0.8)).toBe(0.8);
    expect(clampSplitRatio(0.48, 0.2, 0.8)).toBe(0.48);
    expect(clampSplitRatio(Number.NaN, 0.2, 0.8)).toBe(0.2);

    const css = readFileSync(path.resolve(import.meta.dirname, "../styles.css"), "utf8");
    expect(css).toContain(".sp-beans-tab");
    expect(css).toContain(".sp-splitter-h");
    expect(css).toContain(".sp-splitter-v");
    expect(css).toContain("touch-action: none");
  });
});
