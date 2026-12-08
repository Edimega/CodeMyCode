import { createContext, useCallback, useContext, useEffect, useMemo, useState } from "react";
import type { PropsWithChildren } from "react";
import type { UiLanguage } from "../ipc/contracts";
import { loadConfig } from "../ipc/client";
import { interpolate, messages, type MessageKey } from "./messages";

interface I18nContextValue {
  language: UiLanguage;
  isLoading: boolean;
  setLanguage: (language: UiLanguage) => void;
  t: (key: MessageKey, values?: Record<string, string | number>) => string;
}

const I18nContext = createContext<I18nContextValue | null>(null);

export const I18nProvider = ({ children, initialLanguage }: PropsWithChildren<{ initialLanguage?: UiLanguage }>) => {
  const [language, setLanguageState] = useState<UiLanguage | null>(initialLanguage ?? null);
  const [isLoading, setIsLoading] = useState(initialLanguage === undefined);

  useEffect(() => {
    if (initialLanguage !== undefined) {
      setLanguageState(initialLanguage);
      setIsLoading(false);
      return;
    }
    let disposed = false;
    const resolveLanguage = async () => {
      try {
        const config = await loadConfig();
        if (!disposed) setLanguageState(config.ui_language === "es" ? "es" : "en");
      } catch {
        if (!disposed) setLanguageState("en");
      } finally {
        if (!disposed) setIsLoading(false);
      }
    };
    void resolveLanguage();
    return () => { disposed = true; };
  }, [initialLanguage]);

  const resolvedLanguage = language ?? "en";
  const setLanguage = useCallback((nextLanguage: UiLanguage) => {
    setLanguageState(nextLanguage);
  }, []);
  const t = useCallback(
    (key: MessageKey, values?: Record<string, string | number>) => interpolate(messages[resolvedLanguage][key], values),
    [resolvedLanguage],
  );
  const value = useMemo(() => ({ language: resolvedLanguage, isLoading, setLanguage, t }), [isLoading, resolvedLanguage, setLanguage, t]);
  return <I18nContext.Provider value={value}>{children}</I18nContext.Provider>;
};

export const useI18n = (): I18nContextValue => {
  const context = useContext(I18nContext);
  if (!context) throw new Error("useI18n must be used inside I18nProvider");
  return context;
};
