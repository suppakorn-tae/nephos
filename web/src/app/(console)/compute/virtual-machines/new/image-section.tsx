// Image picker for the Create Virtual Machine page: the offered releases as
// cards grouped by distro, the build Select (latest first) and the Basic-image
// warning (IMG-09, IMG-17, IMG-19).

'use client';

import { Radio, RadioGroup } from 'react-aria-components';
import { Badge } from '@/components/ui/badge';
import { cn, focusRing } from '@/components/ui/cn';
import { Select, SelectItem } from '@/components/ui/select';
import { useTimeZone } from '@/components/ui/time';
import { formatDateTime } from '@/lib/format';
import type { BuildView, FamilyView } from './create-vm-api';
import {
  buildsFor,
  isBasic,
  isPastEol,
  resolvedBuild,
  type CreateVmData,
  type CreateVmForm as CreateVmFormState,
} from './create-vm-model';

/** The callout shown for a Basic build (IMG-09): plain-words limitations. */
const BASIC_FALLBACK =
  'cloud-init and the guest agent were not confirmed by the test boot: SSH keys, ' +
  'password and add-ons may not be applied; the console works.';

/** Full or Basic for a build's test result; failed builds are never offered. */
function testLabel(build: BuildView): 'Full' | 'Basic' {
  return build.test_result === 'basic' ? 'Basic' : 'Full';
}

/** The pulled date in the user's zone, e.g. "20 Nov 2026" (times live in UTC, AD-11). */
function pulledDate(build: BuildView, zone: string): string {
  return formatDateTime(build.pulled_at, { timeZone: zone, date: true, zone: false });
}

interface BuildOption {
  id: string;
  label: string;
}

/**
 * The build options: "Latest (<date>, Full|Basic)" first (IMG-17), then each
 * offered build newest first as "<pulled_at date> · Full|Basic".
 */
function buildOptions(builds: BuildView[], zone: string): BuildOption[] {
  const latest = builds[0];
  const options: BuildOption[] = [
    {
      id: 'latest',
      label: latest
        ? `Latest (${pulledDate(latest, zone)}, ${testLabel(latest)})`
        : 'Latest',
    },
  ];
  for (const build of builds) {
    options.push({ id: build.id, label: `${pulledDate(build, zone)} · ${testLabel(build)}` });
  }
  return options;
}

/**
 * `FamilyView.logo` is the logo key the picker shows (the distro name,
 * lower-case). A value that is a URL or a path under `web/public/` renders as
 * an image; a key with no asset falls back to a decorative initial tile.
 */
function DistroLogo({ logo }: { logo: string }) {
  if (logo.startsWith('http://') || logo.startsWith('https://') || logo.startsWith('/')) {
    // A URL or a path under web/public/; the logo is small and decorative.
    // eslint-disable-next-line @next/next/no-img-element
    return <img src={logo} alt="" className="size-8 shrink-0 rounded-sm object-contain" />;
  }
  return (
    <span
      aria-hidden="true"
      className={cn(
        'flex size-8 shrink-0 items-center justify-center rounded-sm',
        'bg-accent-soft text-sm font-semibold text-accent-text',
      )}
    >
      {logo.charAt(0).toUpperCase() || '?'}
    </span>
  );
}

function ReleaseCard({ family }: { family: FamilyView }) {
  return (
    <Radio
      value={family.id}
      className={cn(
        'group flex cursor-pointer items-center gap-3 rounded-sm border border-border bg-layer p-3',
        'data-[hovered]:bg-hover data-[selected]:border-accent-text data-[selected]:bg-accent-soft',
        focusRing,
      )}
    >
      <DistroLogo logo={family.logo} />
      <span className="flex min-w-0 flex-col">
        <span className="truncate text-sm font-medium text-fg">{family.display_name}</span>
        <span className="text-sm text-fg-secondary">{family.release}</span>
      </span>
      {isPastEol(family.eol_standard ?? null) ? <Badge tone="warning">End of life</Badge> : null}
      {family.is_default ? <Badge tone="info">Default</Badge> : null}
    </Radio>
  );
}

interface DistroGroup {
  distro: string;
  families: FamilyView[];
}

/** The offered families grouped by distro, keeping the API's order. */
function groupByDistro(families: FamilyView[]): DistroGroup[] {
  const groups: DistroGroup[] = [];
  for (const family of families) {
    const group = groups.find((g) => g.distro === family.distro);
    if (group) group.families.push(family);
    else groups.push({ distro: family.distro, families: [family] });
  }
  return groups;
}

export interface ImageSectionProps {
  data: CreateVmData;
  form: CreateVmFormState;
  onChange: (form: CreateVmFormState) => void;
}

/**
 * Cards are radios in a React Aria RadioGroup, so arrow keys move the
 * selection. Picking a release resets the build to `latest` (IMG-17), and a
 * Basic build shows what will not work before the user creates the machine
 * (IMG-09).
 */
export function ImageSection({ data, form, onChange }: ImageSectionProps) {
  const zone = useTimeZone();
  const offered = data.families.filter((family) => family.offered);
  const groups = groupByDistro(offered);
  // A picked device needs a Full image (DEV-03): the build offer narrows.
  const builds = buildsFor(data, form.releaseId, form.deviceId !== null);
  const options = buildOptions(builds, zone);
  const basic = isBasic(resolvedBuild(data, form));

  const pickRelease = (releaseId: string) => {
    onChange({ ...form, releaseId, buildId: 'latest' });
  };

  return (
    <section aria-labelledby="create-vm-image" className="flex flex-col gap-4">
      <div className="flex flex-col gap-1">
        <h2 id="create-vm-image" className="text-base font-semibold text-fg">
          Image
        </h2>
        <p className="text-sm text-fg-secondary">
          The release and the build the Virtual Machine is created from.
        </p>
      </div>

      {groups.length === 0 ? (
        <p className="text-sm text-fg-secondary">
          No image releases are offered for Create Virtual Machine yet.
        </p>
      ) : null}

      {groups.map((group) => (
        <div key={group.distro} className="flex flex-col gap-2">
          <h3 className="text-sm font-medium text-fg-secondary">{group.distro}</h3>
          <RadioGroup
            aria-label={`${group.distro} releases`}
            value={form.releaseId}
            onChange={pickRelease}
            className="grid grid-cols-1 gap-2 sm:grid-cols-2"
          >
            {group.families.map((family) => (
              <ReleaseCard key={family.id} family={family} />
            ))}
          </RadioGroup>
        </div>
      ))}

      <Select
        label="Build"
        items={options}
        selectedKey={form.buildId}
        onChange={(id) => onChange({ ...form, buildId: String(id) })}
        className="sm:max-w-md"
      >
        {(option) => (
          <SelectItem id={option.id} textValue={option.label}>
            {option.label}
          </SelectItem>
        )}
      </Select>

      {basic ? (
        <div
          role="status"
          className="flex flex-col gap-1.5 rounded-sm border border-border bg-layer-2 px-4 py-3"
        >
          <p className="flex items-center gap-2 text-sm font-medium text-fg">
            <Badge tone="warning">Basic image</Badge>
            <span>This build boots, but only the console is confirmed.</span>
          </p>
          {resolvedBuild(data, form)?.limitations.length ? (
            <ul className="list-inside list-disc text-sm text-fg-secondary">
              {resolvedBuild(data, form)!.limitations.map((limitation) => (
                <li key={limitation}>{limitation}</li>
              ))}
            </ul>
          ) : (
            <p className="text-sm text-fg-secondary">{BASIC_FALLBACK}</p>
          )}
        </div>
      ) : null}
    </section>
  );
}