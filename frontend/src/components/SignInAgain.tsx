import { useI18n } from "@/lib/i18n";
import type { SignIn } from "@/lib/types";
import { cn } from "@/lib/utils";
import { sendCommand } from "../model.js";

interface SignInAgainProps {
  className?: string;
  id: string;
  /** Null for a card that needs no sign-in, or that this app cannot sign in. */
  signIn: SignIn | null;
}

/**
 * The way back in for an account whose session ended. The host opens the page in the Chrome
 * profile that the account uses; the button stays while it waits, since the page may be closed.
 */
export function SignInAgain({ className, id, signIn }: SignInAgainProps) {
  const { t } = useI18n();
  if (!signIn) return null;
  return (
    <div className={cn("sign-in-again", className)}>
      {signIn.error ? (
        <p role="alert">{t(signIn.error)}</p>
      ) : signIn.waiting ? (
        <p role="status">{t("Finish the sign-in in the browser. This account then updates by itself.")}</p>
      ) : null}
      <button type="button" className="mac-retry-button" onClick={() => sendCommand("sign-in", { id })}>
        {t(signIn.waiting ? "Open the page again" : "Sign in again")}
      </button>
    </div>
  );
}
