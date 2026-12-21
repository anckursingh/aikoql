import { useMemo, useState } from "react";
import * as Dialog from "@radix-ui/react-dialog";
import { Search, ArrowRight, SunMoon, Building2, LogOut } from "lucide-react";
import type { PanelId, ThemeMode } from "@/types";
import { cn } from "@/lib/utils";

interface NavItemMeta {
  id: PanelId;
  label: string;
  group: string;
  description: string;
}

interface CommandPaletteProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  navItems: NavItemMeta[];
  tenants: string[];
  theme: ThemeMode;
  onNavigate: (panel: PanelId) => void;
  onSelectTenant: (tenant: string) => void;
  onSetTheme: (mode: ThemeMode) => void;
  onLogout: () => void;
}

interface CommandAction {
  id: string;
  label: string;
  hint: string;
  group: string;
  icon: "nav" | "tenant" | "theme" | "logout";
  run: () => void;
}

export function CommandPalette({
  open,
  onOpenChange,
  navItems,
  tenants,
  theme,
  onNavigate,
  onSelectTenant,
  onSetTheme,
  onLogout,
}: CommandPaletteProps) {
  const [query, setQuery] = useState("");
  const [activeIndex, setActiveIndex] = useState(0);

  const actions = useMemo<CommandAction[]>(() => {
    const list: CommandAction[] = navItems.map((item) => ({
      id: `nav-${item.id}`,
      label: item.label,
      hint: item.description,
      group: "Go to",
      icon: "nav",
      run: () => onNavigate(item.id),
    }));

    list.push({
      id: "tenant-default",
      label: "Switch tenant: Default (all visible)",
      hint: "Global tenant context",
      group: "Tenant",
      icon: "tenant",
      run: () => onSelectTenant(""),
    });

    for (const t of tenants) {
      list.push({
        id: `tenant-${t}`,
        label: `Switch tenant: ${t}`,
        hint: "Global tenant context",
        group: "Tenant",
        icon: "tenant",
        run: () => onSelectTenant(t),
      });
    }

    for (const mode of ["auto", "light", "dark"] as ThemeMode[]) {
      list.push({
        id: `theme-${mode}`,
        label: `Theme: ${mode[0].toUpperCase() + mode.slice(1)}`,
        hint: theme === mode ? "Current" : "Switch appearance",
        group: "Appearance",
        icon: "theme",
        run: () => onSetTheme(mode),
      });
    }

    list.push({
      id: "logout",
      label: "Sign out",
      hint: "End current session",
      group: "Session",
      icon: "logout",
      run: onLogout,
    });

    return list;
  }, [navItems, tenants, theme, onNavigate, onSelectTenant, onSetTheme, onLogout]);

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return actions;
    return actions.filter(
      (a) =>
        a.label.toLowerCase().includes(q) ||
        a.hint.toLowerCase().includes(q) ||
        a.group.toLowerCase().includes(q)
    );
  }, [actions, query]);

  const execute = (action?: CommandAction) => {
    if (!action) return;
    action.run();
    setQuery("");
    setActiveIndex(0);
    onOpenChange(false);
  };

  return (
    <Dialog.Root
      open={open}
      onOpenChange={(next) => {
        onOpenChange(next);
        if (!next) {
          setQuery("");
          setActiveIndex(0);
        }
      }}
    >
      <Dialog.Portal>
        <Dialog.Overlay className="fixed inset-0 z-50 bg-black/55 backdrop-blur-[2px]" />
        <Dialog.Content
          aria-describedby={undefined}
          className="fixed left-1/2 top-[16vh] z-50 w-[min(560px,92vw)] -translate-x-1/2 overflow-hidden rounded-xl border border-[var(--border-strong)] bg-[var(--surface)] shadow-2xl"
        >
          <Dialog.Title className="sr-only">Command Palette</Dialog.Title>
          <div className="flex items-center gap-2 border-b border-[var(--border)] px-3.5 py-2.5">
            <Search className="h-4 w-4 text-[var(--muted)]" />
            <input
              autoFocus
              value={query}
              onChange={(e) => {
                setQuery(e.target.value);
                setActiveIndex(0);
              }}
              onKeyDown={(e) => {
                if (e.key === "ArrowDown") {
                  e.preventDefault();
                  setActiveIndex((i) =>
                    filtered.length ? (i + 1) % filtered.length : 0
                  );
                } else if (e.key === "ArrowUp") {
                  e.preventDefault();
                  setActiveIndex((i) =>
                    filtered.length
                      ? (i - 1 + filtered.length) % filtered.length
                      : 0
                  );
                } else if (e.key === "Enter") {
                  e.preventDefault();
                  execute(filtered[activeIndex]);
                }
              }}
              placeholder="Jump to a panel, switch tenant, or run a command..."
              className="w-full bg-transparent text-sm text-[var(--text-strong)] placeholder:text-[var(--muted)] focus:outline-none"
            />
            <kbd className="rounded border border-[var(--border)] bg-[var(--surface-elevated)] px-1.5 py-0.5 text-[11px] font-mono text-[var(--muted)]">
              ESC
            </kbd>
          </div>
          <div className="max-h-[340px] overflow-y-auto p-1.5">
            {filtered.length === 0 ? (
              <div className="px-3 py-8 text-center text-sm text-[var(--muted)]">
                No matching commands.
              </div>
            ) : (
              filtered.map((action, idx) => (
                <button
                  key={action.id}
                  type="button"
                  onMouseEnter={() => setActiveIndex(idx)}
                  onClick={() => execute(action)}
                  className={cn(
                    "flex w-full items-center justify-between gap-3 rounded-lg px-3 py-2 text-left text-sm cursor-pointer",
                    idx === activeIndex
                      ? "bg-[var(--accent-soft)] text-[var(--text-strong)]"
                      : "text-[var(--text)] hover:bg-[var(--surface-elevated)]"
                  )}
                >
                  <div className="flex items-center gap-2.5 min-w-0">
                    {action.icon === "nav" && (
                      <ArrowRight className="h-3.5 w-3.5 shrink-0 text-[var(--accent)]" />
                    )}
                    {action.icon === "tenant" && (
                      <Building2 className="h-3.5 w-3.5 shrink-0 text-[var(--purple)]" />
                    )}
                    {action.icon === "theme" && (
                      <SunMoon className="h-3.5 w-3.5 shrink-0 text-[var(--amber)]" />
                    )}
                    {action.icon === "logout" && (
                      <LogOut className="h-3.5 w-3.5 shrink-0 text-[var(--red)]" />
                    )}
                    <div className="min-w-0">
                      <div className="truncate font-medium">{action.label}</div>
                      <div className="truncate text-xs text-[var(--muted)]">
                        {action.hint}
                      </div>
                    </div>
                  </div>
                  <span className="shrink-0 text-[11px] uppercase tracking-wider text-[var(--muted)]">
                    {action.group}
                  </span>
                </button>
              ))
            )}
          </div>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}
