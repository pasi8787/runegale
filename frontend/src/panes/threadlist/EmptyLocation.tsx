import { t } from "../../i18n";

export function EmptyLocation() {
  return <p data-testid="empty-location">{t("states.empty_location")}</p>;
}