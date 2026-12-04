import { useDeferredValue, useEffect, useMemo, useState } from "react";
import { bridge } from "../bridge";
import type { Strings } from "../i18n";
import type { CronExplainResult, ProjectSnapshot, SpelValidateResult } from "../types";

const DATA_STEP = 60;

interface Props {
  snapshot: ProjectSnapshot;
  t: Strings;
  isZh: boolean;
  initialCron?: string | null;
}

export function DataSpelTab({ snapshot, t, isZh, initialCron }: Props) {
  const [filterQuery, setFilterQuery] = useState("");
  const deferredFilter = useDeferredValue(filterQuery);
  const [visibleEntitiesCount, setVisibleEntitiesCount] = useState(DATA_STEP);
  const [visibleReposCount, setVisibleReposCount] = useState(DATA_STEP);
  const [visibleSpelCount, setVisibleSpelCount] = useState(DATA_STEP);
  const [visibleScheduledCount, setVisibleScheduledCount] = useState(DATA_STEP);
  const [spelInput, setSpelInput] = useState("#{@orderService.getClass().getSimpleName()}");
  const [spelResult, setSpelResult] = useState<SpelValidateResult | null>(null);
  const [cronInput, setCronInput] = useState(initialCron || "0 */15 * * * *");
  const [cronResult, setCronResult] = useState<CronExplainResult | null>(null);

  useEffect(() => {
    setVisibleEntitiesCount(DATA_STEP);
    setVisibleReposCount(DATA_STEP);
    setVisibleSpelCount(DATA_STEP);
    setVisibleScheduledCount(DATA_STEP);
  }, [deferredFilter]);

  const q = deferredFilter.trim().toLowerCase();
  const filteredEntities = useMemo(
    () =>
      q
        ? snapshot.entities.filter((e) =>
            `${e.name} ${e.tableName} ${e.fqn}`.toLowerCase().includes(q),
          )
        : snapshot.entities,
    [snapshot.entities, q],
  );
  const filteredRepos = useMemo(
    () =>
      q
        ? snapshot.repositories.filter((r) =>
            `${r.name} ${r.entityType}`.toLowerCase().includes(q),
          )
        : snapshot.repositories,
    [snapshot.repositories, q],
  );
  const filteredSpel = useMemo(
    () =>
      q
        ? snapshot.spelSites.filter((s) => s.expr.toLowerCase().includes(q))
        : snapshot.spelSites,
    [snapshot.spelSites, q],
  );
  const filteredScheduled = useMemo(
    () =>
      q
        ? snapshot.scheduledSites.filter((s) =>
            `${s.methodName} ${s.cron ?? ""}`.toLowerCase().includes(q),
          )
        : snapshot.scheduledSites,
    [snapshot.scheduledSites, q],
  );

  const visibleEntities = filteredEntities.slice(0, visibleEntitiesCount);
  const visibleRepos = filteredRepos.slice(0, visibleReposCount);
  const visibleSpel = filteredSpel.slice(0, visibleSpelCount);
  const visibleScheduled = filteredScheduled.slice(0, visibleScheduledCount);

  const validateSpel = async (expr: string) => {
    try {
      const res = await bridge.rpc<SpelValidateResult>("spel.validate", { expression: expr });
      setSpelResult(res);
    } catch {
      setSpelResult({
        valid: expr.trim().length > 0,
        summary: expr,
        error: null,
        beanRefs: [],
        propRefs: [],
      });
    }
  };

  const explainCron = async (expr: string) => {
    try {
      const res = await bridge.rpc<CronExplainResult>("cron.explain", { expression: expr });
      setCronResult(res);
    } catch {
      setCronResult(null);
    }
  };

  useEffect(() => {
    if (initialCron) {
      setCronInput(initialCron);
      void explainCron(initialCron);
    }
  }, [initialCron]);

  const jump = (file: string, line: number) => {
    void bridge.rpc("editor.open", { path: file, line, character: 0 }).catch(() => {});
  };

  return (
    <div className="sp-split">
      <div className="sp-toolbar">
        <input
          className="sp-input grow"
          placeholder={t.common.filterPlaceholder}
          value={filterQuery}
          onChange={(e) => setFilterQuery(e.target.value)}
        />
      </div>
      <div className="sp-grid-2">
        <div className="sp-card">
          <div className="sp-card-title">{t.data.spelTitle}</div>
          <div className="sp-toolbar" style={{ marginBottom: 6 }}>
            <input
              className="sp-input grow sp-mono"
              placeholder={t.data.spelPlaceholder}
              value={spelInput}
              onChange={(e) => setSpelInput(e.target.value)}
            />
            <button
              type="button"
              className="sp-btn primary"
              onClick={() => void validateSpel(spelInput)}
            >
              {t.data.validateBtn}
            </button>
          </div>
          {spelResult && (
            <div className={`sp-banner ${spelResult.valid ? "success" : "danger"}`}>
              <strong>{spelResult.valid ? t.data.valid : t.data.invalid}:</strong>{" "}
              {spelResult.error || spelResult.summary}
              {spelResult.beanRefs.length > 0 && (
                <div className="sp-chips" style={{ marginTop: 4 }}>
                  {spelResult.beanRefs.map((b) => (
                    <span key={b} className="sp-chip green">
                      @{b}
                    </span>
                  ))}
                </div>
              )}
            </div>
          )}
          {filteredSpel.length > 0 && (
            <>
              <div className="sp-chips" style={{ marginTop: 8 }}>
                {visibleSpel.map((sp, idx) => (
                  <button
                    key={idx}
                    type="button"
                    className="sp-btn sp-mono"
                    onClick={() => {
                      setSpelInput(sp.expr);
                      void validateSpel(sp.expr);
                      jump(sp.file, sp.line);
                    }}
                  >
                    {sp.expr}
                  </button>
                ))}
              </div>
              {filteredSpel.length > visibleSpel.length && (
                <div className="sp-toolbar" style={{ justifyContent: "space-between", marginTop: 6 }}>
                  <span className="sp-muted">
                    {t.common.showing} {visibleSpel.length} / {filteredSpel.length}
                  </span>
                  <button
                    type="button"
                    className="sp-btn"
                    onClick={() => setVisibleSpelCount((c) => c + DATA_STEP)}
                  >
                    {t.common.showMore}
                  </button>
                </div>
              )}
            </>
          )}
        </div>

        <div className="sp-card">
          <div className="sp-card-title">{t.data.cronTitle}</div>
          <div className="sp-toolbar" style={{ marginBottom: 6 }}>
            <input
              className="sp-input grow sp-mono"
              placeholder={t.data.cronPlaceholder}
              value={cronInput}
              onChange={(e) => setCronInput(e.target.value)}
            />
            <button
              type="button"
              className="sp-btn primary"
              onClick={() => void explainCron(cronInput)}
            >
              {t.data.explainBtn}
            </button>
          </div>
          {cronResult && (
            <div className={`sp-banner ${cronResult.valid ? "success" : "danger"}`}>
              <div>
                <strong>{cronResult.valid ? t.data.valid : t.data.invalid}:</strong>{" "}
                {cronResult.error || (isZh ? cronResult.summaryZh : cronResult.summaryEn)}
              </div>
              {cronResult.fields.length > 0 && (
                <div className="sp-chips" style={{ marginTop: 4 }}>
                  {cronResult.fields.map(([k, v]) => (
                    <span key={k} className="sp-chip sp-mono">
                      {k}: {v}
                    </span>
                  ))}
                </div>
              )}
            </div>
          )}
          {filteredScheduled.length === 0 ? (
            <div className="sp-muted" style={{ marginTop: 6 }}>
              {t.data.noScheduled}
            </div>
          ) : (
            <>
              <div className="sp-chips" style={{ marginTop: 8 }}>
                {visibleScheduled.map((s, idx) => (
                  <button
                    key={idx}
                    type="button"
                    className="sp-btn"
                    onClick={() => {
                      if (s.cron) {
                        setCronInput(s.cron);
                        void explainCron(s.cron);
                      }
                      jump(s.file, s.line);
                    }}
                  >
                    <span style={{ fontWeight: 600 }}>{s.methodName}</span>
                    <span className="sp-mono sp-muted">
                      {s.cron || s.fixedRate || s.fixedDelay}
                    </span>
                  </button>
                ))}
              </div>
              {filteredScheduled.length > visibleScheduled.length && (
                <div className="sp-toolbar" style={{ justifyContent: "space-between", marginTop: 6 }}>
                  <span className="sp-muted">
                    {t.common.showing} {visibleScheduled.length} / {filteredScheduled.length}
                  </span>
                  <button
                    type="button"
                    className="sp-btn"
                    onClick={() => setVisibleScheduledCount((c) => c + DATA_STEP)}
                  >
                    {t.common.showMore}
                  </button>
                </div>
              )}
            </>
          )}
        </div>
      </div>

      <div className="sp-grid-2">
        <div className="sp-card">
          <div className="sp-card-title">
            {t.data.entitiesTitle} ({filteredEntities.length})
          </div>
          {filteredEntities.length === 0 ? (
            <div className="sp-muted">{t.data.noEntities}</div>
          ) : (
            <>
              <div className="sp-chips">
                {visibleEntities.map((e) => (
                  <button
                    key={e.fqn}
                    type="button"
                    className="sp-btn"
                    onClick={() => jump(e.file, e.line)}
                  >
                    <strong>{e.name}</strong>
                    <span className="sp-mono sp-muted">@{e.tableName}</span>
                    <span className="sp-chip">
                      {e.fields.length} {t.data.fieldsCount}
                    </span>
                  </button>
                ))}
              </div>
              {filteredEntities.length > visibleEntities.length && (
                <div className="sp-toolbar" style={{ justifyContent: "space-between", marginTop: 8 }}>
                  <span className="sp-muted">
                    {t.common.showing} {visibleEntities.length} / {filteredEntities.length}
                  </span>
                  <button
                    type="button"
                    className="sp-btn"
                    onClick={() => setVisibleEntitiesCount((c) => c + DATA_STEP)}
                  >
                    {t.common.showMore}
                  </button>
                </div>
              )}
            </>
          )}
        </div>

        <div className="sp-card">
          <div className="sp-card-title">
            {t.data.repositoriesTitle} ({filteredRepos.length})
          </div>
          {filteredRepos.length === 0 ? (
            <div className="sp-muted">{t.data.noRepos}</div>
          ) : (
            <div className="sp-split">
              {visibleRepos.map((r) => (
                <div key={r.name} style={{ borderBottom: "1px solid var(--sp-border)", paddingBottom: 6 }}>
                  <div
                    style={{ fontWeight: 600, color: "var(--sp-fg-strong)", cursor: "pointer" }}
                    onClick={() => jump(r.file, r.line)}
                  >
                    {r.name}{" "}
                    <span className="sp-mono sp-muted">
                      &lt;{r.entityType}, {r.idType}&gt;
                    </span>
                  </div>
                  {r.methods.map((m) => (
                    <div
                      key={`${r.name}-${m.name}-${m.line}`}
                      style={{ marginTop: 4, paddingLeft: 8, cursor: "pointer" }}
                      onClick={() => jump(r.file, m.line)}
                    >
                      <span className="sp-mono">{m.name}(…)</span>
                      <span className={`sp-chip ${m.valid ? "green" : "danger"}`} style={{ marginLeft: 6 }}>
                        {m.valid ? t.data.valid : t.data.invalid}
                      </span>
                      {m.jpqlPreview && (
                        <div className="sp-mono sp-muted" style={{ fontSize: 10.5 }}>
                          {t.data.jpqlPreview}: {m.jpqlPreview}
                        </div>
                      )}
                      {m.query && (
                        <div className="sp-mono sp-muted" style={{ fontSize: 10.5 }}>
                          {m.query.native ? "SQL" : "JPQL"}: {m.query.text}
                        </div>
                      )}
                    </div>
                  ))}
                </div>
              ))}
              {filteredRepos.length > visibleRepos.length && (
                <div className="sp-toolbar" style={{ justifyContent: "space-between", marginTop: 6 }}>
                  <span className="sp-muted">
                    {t.common.showing} {visibleRepos.length} / {filteredRepos.length}
                  </span>
                  <button
                    type="button"
                    className="sp-btn"
                    onClick={() => setVisibleReposCount((c) => c + DATA_STEP)}
                  >
                    {t.common.showMore}
                  </button>
                </div>
              )}
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
