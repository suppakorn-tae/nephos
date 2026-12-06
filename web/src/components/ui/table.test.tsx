// @vitest-environment jsdom
import { render, screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import { DataTable, type DataTableColumn } from './table';
import { expectNoA11yViolations } from './test-utils';

interface Row {
  id: string;
  name: string;
  memoryMiB: number;
}

const ROWS: Row[] = [
  { id: 'c', name: 'ci-runner', memoryMiB: 2048 },
  { id: 'a', name: 'dev-1', memoryMiB: 8192 },
  { id: 'b', name: 'db-1', memoryMiB: 4096 },
];

const COLUMNS: DataTableColumn<Row>[] = [
  { id: 'name', header: 'Name', isRowHeader: true, cell: (r) => r.name, sortValue: (r) => r.name },
  {
    id: 'memory',
    header: 'Memory',
    align: 'end',
    cell: (r) => `${r.memoryMiB} MiB`,
    sortValue: (r) => r.memoryMiB,
  },
];

function names() {
  return screen.getAllByRole('rowheader').map((cell) => cell.textContent);
}

describe('DataTable', () => {
  it('has no axe violations', async () => {
    render(
      <DataTable
        aria-label="Virtual Machines"
        columns={COLUMNS}
        rows={ROWS}
        emptyState={{ title: 'None' }}
      />,
    );
    await expectNoA11yViolations();
  });

  it('sorts from the keyboard and announces it with aria-sort', async () => {
    const user = userEvent.setup();
    render(
      <DataTable
        aria-label="Virtual Machines"
        columns={COLUMNS}
        rows={ROWS}
        emptyState={{ title: 'None' }}
      />,
    );
    expect(names()).toEqual(['ci-runner', 'dev-1', 'db-1']);
    const header = screen.getByRole('columnheader', { name: /Name/ });
    header.focus();
    await user.keyboard('{Enter}');
    expect(names()).toEqual(['ci-runner', 'db-1', 'dev-1']);
    expect(header.getAttribute('aria-sort')).toBe('ascending');
    await user.keyboard('{Enter}');
    expect(names()).toEqual(['dev-1', 'db-1', 'ci-runner']);
    expect(header.getAttribute('aria-sort')).toBe('descending');

    await user.click(screen.getByRole('columnheader', { name: /Memory/ }));
    expect(names()).toEqual(['ci-runner', 'db-1', 'dev-1']);
  });

  it('shows the empty state with its action', async () => {
    render(
      <DataTable
        aria-label="Virtual Machines"
        columns={COLUMNS}
        rows={[]}
        emptyState={{
          title: 'No Virtual Machines yet',
          description: 'Create one to see it here.',
          action: <button type="button">Create Virtual Machine</button>,
        }}
      />,
    );
    const empty = screen.getByText('No Virtual Machines yet');
    expect(within(empty.parentElement as HTMLElement).getByRole('button')).toBeTruthy();
    await expectNoA11yViolations();
  });

  it('shows a labelled skeleton while loading', async () => {
    render(
      <DataTable
        aria-label="Virtual Machines"
        columns={COLUMNS}
        rows={ROWS}
        isLoading
        emptyState={{ title: 'None' }}
      />,
    );
    expect(screen.getByRole('status', { name: 'Loading' })).toBeTruthy();
    expect(screen.queryByText('ci-runner')).toBeNull();
    await expectNoA11yViolations();
  });

  it('runs onRowAction for Enter on a row', async () => {
    const onRowAction = vi.fn();
    const user = userEvent.setup();
    render(
      <DataTable
        aria-label="Virtual Machines"
        columns={COLUMNS}
        rows={ROWS}
        emptyState={{ title: 'None' }}
        onRowAction={onRowAction}
      />,
    );
    screen.getAllByRole('row')[1]?.focus();
    await user.keyboard('{Enter}');
    expect(onRowAction).toHaveBeenCalledWith(ROWS[0]);
  });
});
