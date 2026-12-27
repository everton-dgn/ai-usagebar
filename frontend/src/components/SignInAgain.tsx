import { useI18n } from "@/lib/i18n";
import type { SignIn } from "@/lib/types";
import { cn } from "@/lib/utils";
import { sendCommand } from "../model.js";

interface SignInButtonProps {
  className?: string;
  id: string;
  signIn: SignIn;
}

/**
 * The host opens the page in the Chrome profile that the account uses. The button stays while
 * the host waits, since the page may be closed.
 */
export function SignInButton({ className, id, signIn }: SignInButtonProps) {
  const { t } = useI18n();
  const label = t(signIn.waiting ? "Open the page again" : "Sign in again");
  return (
    <button type="button" className={cn("mac-retry-button", className)} title={label} onClick={() => sendCommand("sign-in", { id })}>
      {label}
    </button>
  );
}

interface SignInAgainProps {
  className?: string;
  id: string;
  /** Null for a card that needs no sign-in, or that this app cannot sign in. */
  signIn: SignIn | null;
  /** The panel's header has the button. */
  noteOnly?: boolean;
}

/** The way back in for an account whose session ended, and how the last try went. */
export function SignInAgain({ className, id, signIn, noteOnly }: SignInAgainProps) {
  const { t } = useI18n();
  if (!signIn || (noteOnly && !signIn.error && !signIn.waiting)) return null;
  return (
    <div className={cn("sign-in-again", className)}>
      {signIn.error ? (
        <p role="alert">{t(signIn.error)}</p>
      ) : signIn.waiting ? (
        <p role="status">{t("Finish the sign-in in the browser. This account then updates by itself.")}</p>
      ) : null}
      {noteOnly ? null : <SignInButton id={id} signIn={signIn} />}
    </div>
  );
}
