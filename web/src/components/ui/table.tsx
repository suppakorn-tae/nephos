'use client';

import { useMemo, useState, type ReactNode } from 'react';
import {
  Cell,
  Column,
  Row,
  Table,
  TableBody,
  TableHeader,
  type SortDescriptor,
} from 'react-aria-components';
import { cn } from './cn';
import { ChevronDownIcon, ChevronUpIcon } from './icons';
import { SkeletonRows } from './skeleton';

export interface DataTableColumn<T> {
  id: string;
  header: string;
  cell: (row: T) => ReactNode;
  /** Makes the column sortable. Return a string or number to compare. */
  sortValue?: (row: T) => string | number | null | undefined;
  /** The cell that names the row for screen readers (usually the name). One per table. */
  isRowHeader?: boolean;
  align?: 'start' | 'end';
  width?: number | `${number}%`;
}

export interface EmptyStateProps {
  title: string;
  /** Say what this is and what to do next (UX-04: real empty states). */
  description?: string;
  action?: ReactNode;
}

export function EmptyState({ title, description, action }: EmptyStateProps) {
  return (
    <div className="flex flex-col items-center gap-2 px-6 py-12 text-center">
      <p className="text-base font-semibold text-fg">{title}</p>
      {description ? <p className="max-w-md text-sm text-fg-secondary">{description}</p> : null}
      {action ? <div className="mt-2">{action}</div> : null}
    </div>
  );
}

export interface DataTableProps<T extends { id: string | number }> {
  'aria-label': string;
  columns: DataTableColumn<T>[];
  rows: T[];
  emptyState: EmptyStateProps;
  /** Show skeleton rows instead of the body. */
  isLoading?: boolean;
  defaultSort?: SortDescriptor;
  onRowAction?: (row: T) => void;
}

function compare(a: string | number | null | undefined, b: string | number | null | undefined) {
  if (a == null && b == null) return 0;
  if (a == null) return 1;
  if (b == null) return -1;
  if (typeof a === 'number' && typeof b === 'number') return a - b;
  return String(a).localeCompare(String(b), undefined, { numeric: true, sensitivity: 'base' });
}

const headCell =
  'border-b border-border-2 bg-layer-2 px-4 py-2.5 text-left text-xs font-semibold text-fg-secondary outline-none ' +
  'data-[focus-visible]:outline-2 data-[focus-visible]:-outline-offset-2 data-[focus-visible]:outline-focus';

/**
 * A sortable table with a real empty state. Click a sortable header or press
 * Enter/Space on it to sort; the sort is announced (`aria-sort`). Arrow keys
 * move between cells; Enter on a row runs `onRowAction`.
 */
export function DataTable<T extends { id: string | number }>({
  columns,
  rows,
  emptyState,
  isLoading,
  defaultSort,
  onRowAction,
  ...props
}: DataTableProps<T>) {
  const [sort, setSort] = useState<SortDescriptor | undefined>(defaultSort);

  const sorted = useMemo(() => {
    const column = columns.find((candidate) => candidate.id === sort?.column);
    if (!column?.sortValue || !sort) return rows;
    const direction = sort.direction === 'descending' ? -1 : 1;
    const value = column.sortValue;
    return [...rows].sort((a, b) => direction * compare(value(a), value(b)));
  }, [columns, rows, sort]);

  return (
    <div className="overflow-x-auto rounded-sm border border-border bg-layer">
      <Table
        aria-label={props['aria-label']}
        sortDescriptor={sort}
        onSortChange={setSort}
        onRowAction={
          onRowAction
            ? (key) => {
                const row = rows.find((candidate) => String(candidate.id) === String(key));
                if (row) onRowAction(row);
              }
            : undefined
        }
        className="w-full border-collapse text-sm"
      >
        <TableHeader>
          {columns.map((column) => (
            <Column
              key={column.id}
              id={column.id}
              isRowHeader={column.isRowHeader}
              allowsSorting={Boolean(column.sortValue)}
              width={column.width}
              className={cn(headCell, column.align === 'end' && 'text-right')}
            >
              {({ allowsSorting, sortDirection }) => (
                <span
                  className={cn(
                    'inline-flex items-center gap-1',
                    allowsSorting && 'cursor-pointer',
                  )}
                >
                  {column.header}
                  {allowsSorting ? (
                    <span
                      aria-hidden="true"
                      className="flex size-4 items-center justify-center text-fg-muted"
                    >
                      {sortDirection === 'ascending' ? <ChevronUpIcon /> : null}
                      {sortDirection === 'descending' ? <ChevronDownIcon /> : null}
                    </span>
                  ) : null}
                </span>
              )}
            </Column>
          ))}
        </TableHeader>
        <TableBody
          items={isLoading ? [] : sorted}
          renderEmptyState={() =>
            isLoading ? (
              <div className="p-4">
                <SkeletonRows label="Loading" rows={5} />
              </div>
            ) : (
              <EmptyState {...emptyState} />
            )
          }
        >
          {(row) => (
            <Row
              id={row.id}
              className={cn(
                'border-b border-border last:border-b-0 outline-none',
                'data-[hovered]:bg-hover data-[focus-visible]:outline-2 data-[focus-visible]:-outline-offset-2 data-[focus-visible]:outline-focus',
                onRowAction && 'cursor-pointer',
              )}
            >
              {columns.map((column) => (
                <Cell
                  key={column.id}
                  className={cn(
                    'px-4 py-3 text-fg outline-none data-[focus-visible]:outline-2 data-[focus-visible]:-outline-offset-2 data-[focus-visible]:outline-focus',
                    column.align === 'end' && 'text-right tabular-nums',
                  )}
                >
                  {column.cell(row)}
                </Cell>
              ))}
            </Row>
          )}
        </TableBody>
      </Table>
    </div>
  );
}
