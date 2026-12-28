import { t } from "../i18n";

interface OfflineBannerProps {
  onCheckNow?: () => void;
}

export function OfflineBanner({ onCheckNow }: OfflineBannerProps) {
  return (
    <div data-testid="offline-banner" role="status">
      <p>{t("states.offline_banner")}</p>
      {onCheckNow !== undefined && (
        <button type="button" data-testid="offline-check-now" onClick={onCheckNow}>
          {t("states.check_now")}
        </button>
      )}
    </div>
  );
}