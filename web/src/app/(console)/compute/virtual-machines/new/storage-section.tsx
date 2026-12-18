// Boot disk storage picker for the Create Virtual Machine page: the storage
// classes the API offers in a required Select; the default class is preselected.

'use client';

import { Select, SelectItem } from '@/components/ui/select';
import type { CreateVmData, CreateVmForm as CreateVmFormState } from './create-vm-model';

export interface StorageSectionProps {
  data: CreateVmData;
  form: CreateVmFormState;
  onChange: (form: CreateVmFormState) => void;
  error: string | null;
  clearError: () => void;
}

export function StorageSection({ data, form, onChange, error, clearError }: StorageSectionProps) {
  return (
    <section aria-labelledby="create-vm-storage" className="flex flex-col gap-4">
      <div className="flex flex-col gap-1">
        <h2 id="create-vm-storage" className="text-base font-semibold text-fg">
          Storage
        </h2>
        <p className="text-sm text-fg-secondary">The storage class the boot disk is created on.</p>
      </div>
      {data.storageClasses.length === 0 ? (
        <p role="alert" className="text-sm font-medium text-(--ui-danger)">
          No storage classes are available yet. Ask an administrator to add one.
        </p>
      ) : (
        <Select
          label="Boot disk storage"
          items={data.storageClasses}
          selectedKey={form.storageClassId || null}
          onChange={(id) => {
            onChange({ ...form, storageClassId: String(id) });
            clearError();
          }}
          isRequired
          isInvalid={error !== null}
          errorMessage={error ?? undefined}
          className="sm:max-w-md"
        >
          {(storageClass) => (
            <SelectItem
              id={storageClass.id}
              textValue={storageClass.name}
              description={storageClass.description ?? undefined}
            >
              {storageClass.name}
            </SelectItem>
          )}
        </Select>
      )}
    </section>
  );
}
