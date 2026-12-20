import { useMemo, useState } from "react";
import {
  flexRender,
  getCoreRowModel,
  getFilteredRowModel,
  getPaginationRowModel,
  getSortedRowModel,
  useReactTable,
  type ColumnDef,
  type SortingState,
} from "@tanstack/react-table";
import {
  ArrowUpDown,
  ArrowUp,
  ArrowDown,
  Copy,
  Download,
  ExternalLink,
  Search,
} from "lucide-react";
import { cn, downloadText, formatCellValue, rowsToCsv } from "@/lib/utils";

interface DataTableProps {
  rows: Record<string, unknown>[];
  columns?: string[];
  emptyMessage?: string;
  exportName?: string;
  onInspectKoid?: (koid: string) => void;
  onNotify?: (kind: "info" | "success" | "error", msg: string) => void;
  maxHeightClass?: string;
}

export function DataTable({
  rows,
  columns,
  emptyMessage = "No rows returned.",
  exportName = "aikoql-results",
  onInspectKoid,
  onNotify,
  maxHeightClass = "max-h-[460px]",
}: DataTableProps) {
  const [sorting, setSorting] = useState<SortingState>([]);
  const [globalFilter, setGlobalFilter] = useState("");
  const [selectedRow, setSelectedRow] = useState<Record<string, unknown> | null>(
    null
  );

  const colNames = useMemo(() => {
    if (columns && columns.length > 0) return columns;
    const set = new Set<string>();
    for (const r of rows) {
      for (const k of Object.keys(r)) set.add(k);
    }
    return Array.from(set);
  }, [columns, rows]);

  const colDefs = useMemo<ColumnDef<Record<string, unknown>>[]>(() => {
    return colNames.map((name) => ({
      id: name,
      accessorFn: (row) => row[name],
      header: () => name,
      cell: (info) => {
        const raw = info.getValue();
        const text = formatCellValue(raw);
        const isKoid =
          (name === "koid" || name === "id") &&
          typeof raw === "string" &&
          /^[0-9a-f]{16,}$/i.test(raw);
        if (isKoid && onInspectKoid) {
          return (
            <button
              type="button"
              onClick={(e) => {
                e.stopPropagation();
                onInspectKoid(raw);
              }}
              className="inline-flex items-center gap-1 font-mono text-xs text-[var(--accent)] hover:underline cursor-pointer"
              title={`Open ${raw} in Inspector`}
            >
              <span>{text.slice(0, 14)}…</span>
              <ExternalLink className="h-3 w-3 shrink-0" />
            </button>
          );
        }
        return (
          <span
            className="block max-w-[320px] truncate font-mono text-xs"
            title={text}
          >
            {text || <span className="text-[var(--muted)] italic">—</span>}
          </span>
        );
      },
    }));
  }, [colNames, onInspectKoid]);

  const table = useReactTable({
    data: rows,
    columns: colDefs,
    initialState: { pagination: { pageSize: 50 } },
    state: { sorting, globalFilter },
    onSortingChange: setSorting,
    onGlobalFilterChange: setGlobalFilter,
    globalFilterFn: (row, _colId, filterValue: string) => {
      const q = filterValue.toLowerCase();
      return colNames.some((c) =>
        formatCellValue(row.original[c]).toLowerCase().includes(q)
      );
    },
    getCoreRowModel: getCoreRowModel(),
    getSortedRowModel: getSortedRowModel(),
    getFilteredRowModel: getFilteredRowModel(),
    getPaginationRowModel: getPaginationRowModel(),
  });

  const copyText = async (text: string, label: string) => {
    try {
      await navigator.clipboard.writeText(text);
      onNotify?.("success", `Copied ${label}`);
    } catch {
      onNotify?.("error", "Clipboard access denied");
    }
  };

  if (rows.length === 0) {
    return (
      <div className="rounded-lg border border-[var(--border)] bg-[var(--surface)] px-6 py-10 text-center text-sm text-[var(--muted)]">
        {emptyMessage}
      </div>
    );
  }

  const filteredRows = table.getFilteredRowModel().rows.map((r) => r.original);

  return (
    <div className="flex flex-col gap-2">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="relative min-w-[200px] flex-1 max-w-xs">
          <Search className="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
          <input
            type="search"
            value={globalFilter}
            onChange={(e) => setGlobalFilter(e.target.value)}
            placeholder="Filter rows..."
            aria-label="Filter table rows"
            className="w-full rounded-md border border-[var(--border)] bg-[var(--bg)] py-1.5 pl-8 pr-3 text-xs text-[var(--text-strong)] placeholder:text-[var(--muted)] focus:border-[var(--accent)] focus:outline-none"
          />
        </div>
        <div className="flex items-center gap-1.5">
          <span className="mr-1 text-xs text-[var(--muted)]">
            {filteredRows.length === rows.length
              ? `${rows.length} row${rows.length === 1 ? "" : "s"}`
              : `${filteredRows.length} / ${rows.length} rows`}
          </span>
          <button
            type="button"
            onClick={() =>
              copyText(JSON.stringify(filteredRows, null, 2), "JSON")
            }
            className="inline-flex items-center gap-1 rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-2.5 py-1 text-xs font-medium text-[var(--text)] hover:border-[var(--border-strong)] hover:text-[var(--text-strong)] cursor-pointer"
          >
            <Copy className="h-3 w-3" /> JSON
          </button>
          <button
            type="button"
            onClick={() =>
              copyText(rowsToCsv(filteredRows, colNames), "CSV")
            }
            className="inline-flex items-center gap-1 rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-2.5 py-1 text-xs font-medium text-[var(--text)] hover:border-[var(--border-strong)] hover:text-[var(--text-strong)] cursor-pointer"
          >
            <Copy className="h-3 w-3" /> CSV
          </button>
          <button
            type="button"
            onClick={() =>
              downloadText(
                `${exportName}.csv`,
                rowsToCsv(filteredRows, colNames),
                "text/csv;charset=utf-8"
              )
            }
            className="inline-flex items-center gap-1 rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-2.5 py-1 text-xs font-medium text-[var(--text)] hover:border-[var(--border-strong)] hover:text-[var(--text-strong)] cursor-pointer"
          >
            <Download className="h-3 w-3" /> CSV
          </button>
          <button
            type="button"
            onClick={() =>
              downloadText(
                `${exportName}.json`,
                JSON.stringify(filteredRows, null, 2),
                "application/json"
              )
            }
            className="inline-flex items-center gap-1 rounded-md border border-[var(--border)] bg-[var(--surface-elevated)] px-2.5 py-1 text-xs font-medium text-[var(--text)] hover:border-[var(--border-strong)] hover:text-[var(--text-strong)] cursor-pointer"
          >
            <Download className="h-3 w-3" /> JSON
          </button>
        </div>
      </div>

      <div
        className={cn(
          "overflow-auto rounded-lg border border-[var(--border)] bg-[var(--surface)]",
          maxHeightClass
        )}
      >
        <table className="w-full border-collapse text-left">
          <thead className="sticky top-0 z-10 bg-[var(--surface-elevated)]">
            {table.getHeaderGroups().map((hg) => (
              <tr key={hg.id}>
                {hg.headers.map((header) => {
                  const sorted = header.column.getIsSorted();
                  return (
                    <th
                      key={header.id}
                      scope="col"
                      className="border-b border-[var(--border)] px-3 py-2 text-xs font-semibold text-[var(--muted)] whitespace-nowrap"
                    >
                      <button
                        type="button"
                        onClick={header.column.getToggleSortingHandler()}
                        className="inline-flex items-center gap-1 hover:text-[var(--text-strong)] cursor-pointer"
                      >
                        {flexRender(
                          header.column.columnDef.header,
                          header.getContext()
                        )}
                        {sorted === "asc" ? (
                          <ArrowUp className="h-3 w-3 text-[var(--accent)]" />
                        ) : sorted === "desc" ? (
                          <ArrowDown className="h-3 w-3 text-[var(--accent)]" />
                        ) : (
                          <ArrowUpDown className="h-3 w-3 opacity-40" />
                        )}
                      </button>
                    </th>
                  );
                })}
              </tr>
            ))}
          </thead>
          <tbody className="divide-y divide-[var(--border)]">
            {table.getRowModel().rows.map((row) => {
              const isSelected = selectedRow === row.original;
              return (
                <tr
                  key={row.id}
                  onClick={() =>
                    setSelectedRow(isSelected ? null : row.original)
                  }
                  className={cn(
                    "cursor-pointer transition-colors hover:bg-[var(--accent-soft)]",
                    isSelected && "bg-[var(--accent-soft)]"
                  )}
                >
                  {row.getVisibleCells().map((cell) => (
                    <td key={cell.id} className="px-3 py-2 align-top">
                      {flexRender(
                        cell.column.columnDef.cell,
                        cell.getContext()
                      )}
                    </td>
                  ))}
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>

      {table.getPageCount() > 1 && (
        <div className="flex flex-wrap items-center justify-between gap-2 text-xs text-[var(--muted)]">
          <span>
            Page{" "}
            <strong className="text-[var(--text-strong)]">
              {table.getState().pagination.pageIndex + 1}
            </strong>{" "}
            of{" "}
            <strong className="text-[var(--text-strong)]">
              {table.getPageCount()}
            </strong>
          </span>
          <div className="flex items-center gap-2">
            <select
              aria-label="Rows per page"
              value={table.getState().pagination.pageSize}
              onChange={(e) => table.setPageSize(Number(e.target.value))}
              className="rounded border border-[var(--border)] bg-[var(--bg)] px-2 py-1 text-xs text-[var(--text-strong)]"
            >
              {[25, 50, 100, 250].map((sz) => (
                <option key={sz} value={sz}>
                  {sz} / page
                </option>
              ))}
            </select>
            <button
              type="button"
              onClick={() => table.previousPage()}
              disabled={!table.getCanPreviousPage()}
              className="rounded border border-[var(--border)] bg-[var(--surface-elevated)] px-2.5 py-1 text-xs text-[var(--text)] disabled:opacity-40 cursor-pointer"
            >
              Prev
            </button>
            <button
              type="button"
              onClick={() => table.nextPage()}
              disabled={!table.getCanNextPage()}
              className="rounded border border-[var(--border)] bg-[var(--surface-elevated)] px-2.5 py-1 text-xs text-[var(--text)] disabled:opacity-40 cursor-pointer"
            >
              Next
            </button>
          </div>
        </div>
      )}

      {selectedRow && (
        <div className="rounded-lg border border-[var(--border-strong)] bg-[var(--surface-elevated)] p-3">
          <div className="mb-2 flex items-center justify-between gap-2">
            <span className="text-xs font-semibold text-[var(--text-strong)]">
              Row detail
            </span>
            <div className="flex items-center gap-2">
              {typeof selectedRow.koid === "string" && onInspectKoid && (
                <button
                  type="button"
                  onClick={() => onInspectKoid(String(selectedRow.koid))}
                  className="inline-flex items-center gap-1 rounded bg-[var(--accent)] px-2 py-0.5 text-xs font-medium text-[var(--on-accent)] cursor-pointer"
                >
                  <ExternalLink className="h-3 w-3" /> Open in Inspector
                </button>
              )}
              <button
                type="button"
                onClick={() =>
                  copyText(JSON.stringify(selectedRow, null, 2), "row JSON")
                }
                className="text-xs text-[var(--muted)] hover:text-[var(--text-strong)] cursor-pointer"
              >
                Copy JSON
              </button>
              <button
                type="button"
                onClick={() => setSelectedRow(null)}
                className="text-xs text-[var(--muted)] hover:text-[var(--text-strong)] cursor-pointer"
              >
                Close
              </button>
            </div>
          </div>
          <pre className="max-h-48 overflow-auto rounded bg-[var(--bg)] p-2.5 text-xs font-mono text-[var(--text)]">
            {JSON.stringify(selectedRow, null, 2)}
          </pre>
        </div>
      )}
    </div>
  );
}
