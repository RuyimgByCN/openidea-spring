import { useDeferredValue, useEffect, useMemo, useState } from "react";
import { bridge } from "../bridge";
import type { Strings } from "../i18n";
import type { ProjectSnapshot } from "../types";

const CONFIG_PROPS_STEP = 100;
const CONFIG_CLASSES_STEP = 60;

interface Props {
  snapshot: ProjectSnapshot;
  t: Strings;
  onSnapshot: (snap: ProjectSnapshot) => void;
  onToast: (msg: string) => void;
}

export function ConfigTab({ snapshot, t, onSnapshot, onToast }: Props) {
  const [query, setQuery] = useState("");
  const deferredQuery = useDeferredValue(query);
  const [visibleCount, setVisibleCount] = useState(CONFIG_PROPS_STEP);
  const [visibleCpCount, setVisibleCpCount] = useState(CONFIG_CLASSES_STEP);
  const [leftProfile, setLeftProfile] = useState("default");
  const [rightProfile, setRightProfile] = useState(
    snapshot.discoveredProfiles.find((p) => p !== "default") ?? "default",
  );
  const [convertInput, setConvertInput] = useState("server:\n  port: 8080\nspring:\n  application:\n    name: demo\n");
  const [convertOutput, setConvertOutput] = useState("");

  const filteredProps = useMemo(() => {
    const q = deferredQuery.trim().toLowerCase();
    if (!q) return snapshot.effectiveProperties;
    return snapshot.effectiveProperties.filter((p) =>
      `${p.key} ${p.maskedValue} ${p.sourceProfile} ${p.sourceFile}`.toLowerCase().includes(q),
    );
  }, [snapshot.effectiveProperties, deferredQuery]);

  useEffect(() => {
    setVisibleCount(CONFIG_PROPS_STEP);
  }, [deferredQuery, snapshot.activeProfile]);

  const visibleProps = useMemo(
    () => filteredProps.slice(0, visibleCount),
    [filteredProps, visibleCount],
  );
  const visibleCpClasses = useMemo(
    () => snapshot.configPropClasses.slice(0, visibleCpCount),
    [snapshot.configPropClasses, visibleCpCount],
  );

  const badges = snapshot.starters.badges ?? [];

  const selectProfile = async (prof: string) => {
    try {
      const next = await bridge.rpc<ProjectSnapshot>("profile.set", {
        profile: prof === "default" ? "" : prof,
      });
      onSnapshot(next);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err));
    }
  };

  const openDiff = async () => {
    try {
      await bridge.rpc("profile.diff", { leftProfile, rightProfile });
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err));
    }
  };

  const runConvert = async (format: "yaml" | "properties") => {
    try {
      const res = await bridge.rpc<{ converted: string }>("config.convert", {
        format,
        text: convertInput,
      });
      setConvertOutput(res.converted);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err));
    }
  };

  return (
    <div className="sp-split">
      {badges.length > 0 && (
        <div className="sp-card">
          <div className="sp-card-title">{t.config.starters}</div>
          <div className="sp-chips">
            {badges.map((b) => (
              <span key={b} className="sp-chip green">
                {b}
              </span>
            ))}
          </div>
        </div>
      )}

      <div className="sp-grid-2">
        <div className="sp-card">
          <div className="sp-card-title">{t.config.profileSwitcher}</div>
          <div className="sp-chips">
            {snapshot.discoveredProfiles.map((p) => {
              const isActive = (snapshot.activeProfile ?? "default") === p;
              return (
                <button
                  key={p}
                  type="button"
                  className={`sp-btn ${isActive ? "active" : ""}`}
                  onClick={() => void selectProfile(p)}
                >
                  {p}
                </button>
              );
            })}
          </div>
        </div>

        <div className="sp-card">
          <div className="sp-card-title">{t.config.compareProfiles}</div>
          <div className="sp-toolbar">
            <label className="sp-muted">{t.config.leftProfile}:</label>
            <select
              className="sp-select"
              value={leftProfile}
              onChange={(e) => setLeftProfile(e.target.value)}
            >
              {snapshot.discoveredProfiles.map((p) => (
                <option key={p} value={p}>
                  {p}
                </option>
              ))}
            </select>
            <label className="sp-muted">{t.config.rightProfile}:</label>
            <select
              className="sp-select"
              value={rightProfile}
              onChange={(e) => setRightProfile(e.target.value)}
            >
              {snapshot.discoveredProfiles.map((p) => (
                <option key={p} value={p}>
                  {p}
                </option>
              ))}
            </select>
            <button type="button" className="sp-btn primary" onClick={() => void openDiff()}>
              {t.config.openDiff}
            </button>
          </div>
        </div>
      </div>

      <div className="sp-toolbar">
        <input
          className="sp-input grow"
          placeholder={t.config.searchPlaceholder}
          value={query}
          onChange={(e) => setQuery(e.target.value)}
        />
      </div>

      {filteredProps.length === 0 ? (
        <div className="sp-card sp-empty">{t.config.noProperties}</div>
      ) : (
        <div className="sp-table-wrap" style={{ maxHeight: 260 }}>
          <table className="sp-table">
            <thead>
              <tr>
                <th>{t.config.key}</th>
                <th>{t.config.value}</th>
                <th>{t.config.source}</th>
              </tr>
            </thead>
            <tbody>
              {visibleProps.map((p) => (
                <tr
                  key={`${p.key}-${p.sourceFile}-${p.line}`}
                  className="clickable"
                  onClick={() =>
                    void bridge
                      .rpc("editor.open", { path: p.sourceFile, line: p.line, character: 0 })
                      .catch(() => {})
                  }
                >
                  <td className="sp-mono" style={{ color: "var(--sp-fg-strong)" }}>
                    {p.key}
                  </td>
                  <td className="sp-mono">{p.maskedValue}</td>
                  <td>
                    <span className="sp-chip blue">{p.sourceProfile}</span>
                    {p.overriddenFrom.length > 0 && (
                      <div className="sp-muted" style={{ fontSize: 10.5, marginTop: 2 }}>
                        {t.config.overridden}: {p.overriddenFrom.join(", ")}
                      </div>
                    )}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
      {filteredProps.length > visibleProps.length && (
        <div className="sp-toolbar" style={{ justifyContent: "space-between" }}>
          <span className="sp-muted">
            {t.common.showing} {visibleProps.length} / {filteredProps.length}
          </span>
          <button
            type="button"
            className="sp-btn"
            onClick={() => setVisibleCount((c) => c + CONFIG_PROPS_STEP)}
          >
            {t.common.showMore}
          </button>
        </div>
      )}

      {snapshot.configPropClasses.length > 0 && (
        <div className="sp-card">
          <div className="sp-card-title">{t.config.configProps}</div>
          <div className="sp-chips">
            {visibleCpClasses.map((cp) => (
              <button
                key={cp.className}
                type="button"
                className="sp-btn"
                onClick={() =>
                  void bridge
                    .rpc("editor.open", { path: cp.file, line: cp.line, character: 0 })
                    .catch(() => {})
                }
              >
                <span className="sp-mono">{cp.prefix}.*</span> → {cp.className} ({cp.fields.length})
              </button>
            ))}
          </div>
          {snapshot.configPropClasses.length > visibleCpClasses.length && (
            <div className="sp-toolbar" style={{ justifyContent: "space-between", marginTop: 8 }}>
              <span className="sp-muted">
                {t.common.showing} {visibleCpClasses.length} / {snapshot.configPropClasses.length}
              </span>
              <button
                type="button"
                className="sp-btn"
                onClick={() => setVisibleCpCount((c) => c + CONFIG_CLASSES_STEP)}
              >
                {t.common.showMore}
              </button>
            </div>
          )}
        </div>
      )}

      <div className="sp-card">
        <div className="sp-card-title">
          <span>{t.config.converterTitle}</span>
          <div className="sp-chips">
            <button type="button" className="sp-btn" onClick={() => void runConvert("yaml")}>
              {t.config.yamlToProps}
            </button>
            <button type="button" className="sp-btn" onClick={() => void runConvert("properties")}>
              {t.config.propsToYaml}
            </button>
          </div>
        </div>
        <div className="sp-grid-2">
          <textarea
            className="sp-textarea"
            rows={5}
            placeholder={t.config.convertInputPlaceholder}
            value={convertInput}
            onChange={(e) => setConvertInput(e.target.value)}
          />
          <pre className="sp-pre" style={{ minHeight: 92 }}>
            {convertOutput || "..."}
          </pre>
        </div>
      </div>
    </div>
  );
}
