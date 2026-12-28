import { t } from "../i18n";

interface NoAccountsProps {
  connecting: boolean;
  onAddAccount: () => void;
}

export function NoAccounts({ connecting, onAddAccount }: NoAccountsProps) {
  return (
    <div data-testid="no-accounts">
      <p>{t("states.first_run_intro")}</p>
      <button
        type="button"
        data-testid="add-gmail-account"
        disabled={connecting}
        onClick={onAddAccount}
      >
        {t("common.add_gmail_account")}
      </button>
      {connecting && <p data-testid="no-accounts-connecting">{t("common.connecting")}</p>}
    </div>
  );
}