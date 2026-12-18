// Project switcher in the top bar: a popover with a searchable list of projects.

'use client';

import {
  Autocomplete,
  Button,
  Dialog,
  DialogTrigger,
  Input,
  ListBox,
  ListBoxItem,
  Popover,
  SearchField,
  useFilter,
} from 'react-aria-components';
import { CheckIcon, ChevronDownIcon } from '@/components/ui/icons';
import { useProject } from './project-provider';
import { TOP_BAR_FOCUS } from './styles';

/**
 * Type to filter, arrows to move, Enter to pick, Esc to close. The hi-fi shows
 * a small "Project" caption over the current name; the button's accessible
 * name keeps both ("Project: default").
 */
export function ProjectSwitcher() {
  const { projects, project, setProject } = useProject();
  const { contains } = useFilter({ sensitivity: 'base' });

  return (
    <div className="border-l border-[#2a3350]">
      <DialogTrigger>
        <Button
          aria-label={`Project: ${project?.name ?? 'none'}`}
          className={`flex h-12 min-w-40 cursor-pointer items-center gap-3 px-4 text-left data-[hovered]:bg-[#192036] data-[pressed]:bg-[#192036] ${TOP_BAR_FOCUS}`}
        >
          <span className="flex min-w-0 flex-1 flex-col">
            <span className="text-[11px] leading-4 text-[#9ba3b5]">Project</span>{' '}
            <span className="max-w-48 truncate text-sm leading-5 text-[#f2f4f8]">
              {project?.name ?? 'None'}
            </span>
          </span>
          <ChevronDownIcon className="shrink-0 text-[#f2f4f8]" />
        </Button>
        <Popover
          placement="bottom start"
          className="w-72 rounded-sm border border-border-2 bg-layer shadow-(--ui-shadow) data-[entering]:opacity-0 motion-safe:transition-opacity"
        >
          <Dialog aria-label="Switch project" className="flex flex-col outline-none">
            {({ close }) => (
              <Autocomplete filter={contains}>
                <SearchField
                  aria-label="Search projects"
                  autoFocus
                  className="border-b border-border p-2"
                >
                  <Input
                    placeholder="Search projects"
                    className="h-8 w-full rounded-sm border border-border-strong bg-layer-2 px-2 text-sm text-fg outline-none placeholder:text-fg-muted focus-visible:outline-2 focus-visible:outline-focus"
                  />
                </SearchField>
                <ListBox
                  aria-label="Projects"
                  items={projects}
                  onAction={(key) => {
                    setProject(String(key));
                    close();
                  }}
                  className="max-h-72 overflow-auto p-1 outline-none"
                  renderEmptyState={() => (
                    <div className="px-3 py-2 text-sm text-fg-muted">No matching projects.</div>
                  )}
                >
                  {(item) => (
                    <ListBoxItem
                      id={item.id}
                      textValue={item.name}
                      className="flex cursor-pointer items-center gap-2 rounded-sm px-3 py-2 text-sm text-fg outline-none data-[focused]:bg-hover data-[focus-visible]:outline-2 data-[focus-visible]:-outline-offset-2 data-[focus-visible]:outline-focus"
                    >
                      <span className="flex-1 truncate">{item.name}</span>
                      {item.id === project?.id ? (
                        <>
                          <span className="sr-only">, current</span>
                          <CheckIcon className="shrink-0 text-accent-text" />
                        </>
                      ) : null}
                    </ListBoxItem>
                  )}
                </ListBox>
              </Autocomplete>
            )}
          </Dialog>
        </Popover>
      </DialogTrigger>
    </div>
  );
}
