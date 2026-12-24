import React from "react";
import {
  Archive,
  ChevronLeft,
  ChevronRight,
  Download,
  FileText,
  Folder,
  Home,
  Lock,
  Monitor,
  Layers,
} from "lucide-react";
import { SimpleTooltip } from "@/components/ui/primitives";
import { cn } from "@/lib/utils";
import { basename } from "@/lib/format";
import type { QuickPlace } from "@/types/archive";

export type EntryFilterKind = "all" | "files" | "folders" | "encrypted";

interface SidebarProps {
  collapsed: boolean;
  onToggleCollapse: () => void;
  quickPlaces: QuickPlace[];
  activeDiskPath: string | null;
  activeArchivePath: string | null;
  recentArchives: string[];
  onOpenDiskPlace: (path: string) => void;
  onOpenArchive: (path: string) => void;
  entryFilter: EntryFilterKind;
  onChangeFilter: (filter: EntryFilterKind) => void;
  hasOpenArchive: boolean;
}

export function Sidebar({
  collapsed,
  onToggleCollapse,
  quickPlaces,
  activeDiskPath,
  activeArchivePath,
  recentArchives,
  onOpenDiskPlace,
  onOpenArchive,
  entryFilter,
  onChangeFilter,
  hasOpenArchive,
}: SidebarProps) {
  const placeIcon = (id: string) => {
    switch (id) {
      case "home":
        return <Home className="size-4 shrink-0" />;
      case "desktop":
        return <Monitor className="size-4 shrink-0" />;
      case "downloads":
        return <Download className="size-4 shrink-0" />;
      default:
        return <FileText className="size-4 shrink-0" />;
    }
  };

  return (
    <aside
      aria-label="Sidebar navigation"
      className={cn(
        "flex shrink-0 flex-col justify-between overflow-hidden px-1.5 pb-2",
        collapsed ? "w-[52px]" : "w-[248px]",
      )}
    >
      <div className="flex min-h-0 flex-1 flex-col gap-3 overflow-y-auto pr-0.5">
        {/* Collapse toggle header */}
        <div className="flex items-center justify-between px-2 pt-1">
          {!collapsed ? (
            <span className="text-[12px] font-semibold text-[var(--rr-text-muted)]">
              Places
            </span>
          ) : null}
          <SimpleTooltip content={collapsed ? "Expand sidebar" : "Collapse sidebar"} side="right">
            <button
              type="button"
              onClick={onToggleCollapse}
              aria-label={collapsed ? "Expand sidebar" : "Collapse sidebar"}
              className="inline-flex size-6 cursor-pointer items-center justify-center rounded-[var(--rr-r-4)] text-[var(--rr-text-subtle)] transition-colors hover:bg-[var(--rr-wash)] hover:text-foreground"
            >
              {collapsed ? <ChevronRight className="size-4" /> : <ChevronLeft className="size-4" />}
            </button>
          </SimpleTooltip>
        </div>

        {/* Quick Places */}
        <nav className="flex flex-col gap-0.5" aria-label="Quick access">
          {quickPlaces.map((place) => {
            const active = !activeArchivePath && activeDiskPath === place.path;
            return (
              <SidebarItem
                key={place.id}
                collapsed={collapsed}
                active={active}
                icon={placeIcon(place.id)}
                label={place.label}
                onClick={() => onOpenDiskPlace(place.path)}
              />
            );
          })}
        </nav>

        {/* Archive entry filters */}
        {hasOpenArchive ? (
          <div className="flex flex-col gap-1">
            {!collapsed ? (
              <>
                <div className="mx-2 my-1 h-px bg-[var(--rr-line)]" />
                <span className="px-2 text-[12px] font-semibold text-[var(--rr-text-muted)]">
                  Archive scope
                </span>
              </>
            ) : (
              <div className="mx-2 my-1 h-px bg-[var(--rr-line)]" />
            )}
            <div className="flex flex-col gap-0.5">
              <SidebarItem
                collapsed={collapsed}
                active={entryFilter === "all"}
                icon={<Layers className="size-4 shrink-0" />}
                label="All entries"
                onClick={() => onChangeFilter("all")}
              />
              <SidebarItem
                collapsed={collapsed}
                active={entryFilter === "folders"}
                icon={<Folder className="size-4 shrink-0" />}
                label="Folders only"
                onClick={() => onChangeFilter("folders")}
              />
              <SidebarItem
                collapsed={collapsed}
                active={entryFilter === "files"}
                icon={<FileText className="size-4 shrink-0" />}
                label="Files only"
                onClick={() => onChangeFilter("files")}
              />
              <SidebarItem
                collapsed={collapsed}
                active={entryFilter === "encrypted"}
                icon={<Lock className="size-4 shrink-0" />}
                label="Encrypted"
                onClick={() => onChangeFilter("encrypted")}
              />
            </div>
          </div>
        ) : null}

        {/* Recent Archives */}
        {recentArchives.length > 0 ? (
          <div className="flex flex-col gap-1">
            <div className="mx-2 my-1 h-px bg-[var(--rr-line)]" />
            {!collapsed ? (
              <span className="px-2 text-[12px] font-semibold text-[var(--rr-text-muted)]">
                Recent archives
              </span>
            ) : null}
            <div className="flex flex-col gap-0.5">
              {recentArchives.slice(0, 6).map((path) => (
                <SidebarItem
                  key={path}
                  collapsed={collapsed}
                  active={activeArchivePath === path}
                  icon={<Archive className="size-4 shrink-0 text-[var(--rr-signal)]" />}
                  label={basename(path)}
                  title={path}
                  onClick={() => onOpenArchive(path)}
                />
              ))}
            </div>
          </div>
        ) : null}
      </div>
    </aside>
  );
}

function SidebarItem({
  collapsed,
  active,
  icon,
  label,
  title,
  onClick,
}: {
  key?: React.Key;
  collapsed: boolean;
  active: boolean;
  icon: React.ReactNode;
  label: string;
  title?: string;
  onClick: () => void;
}) {
  const button = (
    <button
      type="button"
      onClick={onClick}
      title={title}
      aria-current={active ? "page" : undefined}
      className={cn(
        "flex h-8 w-full cursor-pointer items-center gap-2.5 rounded-[var(--rr-r-8)] px-2.5 text-left text-[13px] transition-colors duration-[120ms]",
        active
          ? "bg-[var(--rr-selected)] font-semibold text-foreground"
          : "text-[var(--rr-text-muted)] hover:bg-[var(--rr-wash)] hover:text-foreground",
        collapsed && "justify-center px-0",
      )}
    >
      <span className={cn(active ? "text-[var(--rr-signal)]" : "text-[var(--rr-text-subtle)]")}>
        {icon}
      </span>
      {!collapsed ? <span className="truncate">{label}</span> : null}
    </button>
  );

  if (collapsed) {
    return (
      <SimpleTooltip content={label} side="right">
        {button}
      </SimpleTooltip>
    );
  }
  return button;
}
