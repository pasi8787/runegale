import { t } from "../i18n";
import type { SyncProgressSummary } from "../store/stateMachine";

interface SyncProgressProps {
  progress?: SyncProgressSummary;
}

export function SyncProgress({ progress }: SyncProgressProps) {
  return (
    <div data-testid="sync-progress" aria-live="polite">
      <p>{t("states.sync_in_progress")}</p>
      {progress !== undefined && (
        <p data-testid="sync-progress-detail">
          {t("states.sync_progress_detail", {
            phase: t(`states.phase_${progress.phase}`),
            fetched: progress.fetched,
            total_estimate: progress.total_estimate,
          })}
        </p>
      )}
    </div>
  );
}