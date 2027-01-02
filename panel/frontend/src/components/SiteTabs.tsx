import { useCallback } from "react";
import { useSearchParams } from "react-router-dom";
import TabBar from "./TabBar";

const TABS = [
  { id: "overview", label: "Overview" },
  { id: "analytics", label: "Analytics" },
  { id: "domains", label: "Domains & SSL" },
  { id: "performance", label: "Performance" },
  { id: "security", label: "Security" },
  { id: "logs", label: "Logs" },
  { id: "settings", label: "Settings" },
] as const;

export type SiteTab = (typeof TABS)[number]["id"];

/** The open tab, kept in `?tab=` so a link and the back button lead to it. */
export function useSiteTab(): [SiteTab, (tab: SiteTab) => void] {
  const [params, setParams] = useSearchParams();
  const tab = TABS.find((t) => t.id === params.get("tab"))?.id ?? "overview";
  const select = useCallback(
    (next: SiteTab) =>
      setParams((current) => {
        const changed = new URLSearchParams(current);
        if (next === "overview") changed.delete("tab");
        else changed.set("tab", next);
        return changed;
      }),
    [setParams],
  );
  return [tab, select];
}

export default function SiteTabs({ current, onSelect }: { current: SiteTab; onSelect: (tab: SiteTab) => void }) {
  return <TabBar tabs={TABS} label="Site sections" current={current} onSelect={onSelect} />;
}
