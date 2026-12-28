import { t } from "../i18n";

interface AccountErrorProps {
  accountEmail: string;
  errorCode: string;
  errorMessage?: string;
  onReconnect: () => void;
  reconnecting?: boolean;
}

export function AccountError({
  accountEmail,
  errorCode,
  errorMessage,
  onReconnect,
  reconnecting,
}: AccountErrorProps) {
  return (
    <div data-testid="account-error">
      <p data-testid="account-error-text" role="alert">
        {t(`errors.${errorCode}`, { account: accountEmail, detail: errorMessage ?? "" })}
      </p>
      <button
        type="button"
        data-testid="account-error-reconnect"
        disabled={reconnecting === true}
        onClick={onReconnect}
      >
        {t(reconnecting === true ? "common.connecting" : "states.reconnect_account")}
      </button>
    </div>
  );
}