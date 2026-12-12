// Device picker for the Create Virtual Machine page: the project's free
// devices in a Select (DEV-03). A picked device places the Virtual Machine on
// the device's host and needs a Full image build.

'use client';

import { Select, SelectItem } from '@/components/ui/select';
import type { DeviceView } from './create-vm-api';
import {
  applyDevice,
  freeDevices,
  type CreateVmData,
  type CreateVmForm as CreateVmFormState,
} from './create-vm-model';

/** The kind of hardware in the option text, e.g. "NVIDIA GPU". */
const KIND_LABEL: Record<DeviceView['kind'], string> = {
  gpu: 'GPU',
  pci: 'PCI',
  usb: 'USB',
};

interface DeviceOption {
  id: string;
  label: string;
}

/** The "No device" entry plus one entry per free device (DEV-03). */
function deviceOptions(devices: DeviceView[]): DeviceOption[] {
  return [
    { id: 'none', label: 'No device' },
    ...devices.map((device) => ({
      id: device.id,
      label: `${device.name} · ${KIND_LABEL[device.kind]}`,
    })),
  ];
}

export interface DeviceSectionProps {
  data: CreateVmData;
  form: CreateVmFormState;
  onChange: (form: CreateVmFormState) => void;
}

/**
 * The device pick (DEV-03): only free devices are offered — a device that
 * already holds a Virtual Machine is hidden. The pick places the Virtual
 * Machine on the device's host, which the form says before it happens.
 */
export function DeviceSection({ data, form, onChange }: DeviceSectionProps) {
  const free = freeDevices(data);
  const options = deviceOptions(free);

  return (
    <section aria-labelledby="create-vm-device" className="flex flex-col gap-4">
      <div className="flex flex-col gap-1">
        <h2 id="create-vm-device" className="text-base font-semibold text-fg">
          Device
        </h2>
        <p className="text-sm text-fg-secondary">
          A mapped GPU, PCI or USB device the project may use. Picking one places the Virtual
          Machine on the device&apos;s host and needs a Full image build.
        </p>
      </div>

      {free.length === 0 ? (
        <p className="text-sm text-fg-secondary">
          No free devices are granted to this project yet.
        </p>
      ) : (
        <Select
          label="Device"
          items={options}
          selectedKey={form.deviceId ?? 'none'}
          onChange={(id) =>
            onChange(applyDevice(form, data, id === 'none' ? null : String(id)))
          }
          className="sm:max-w-md"
        >
          {(option) => (
            <SelectItem id={option.id} textValue={option.label}>
              {option.label}
            </SelectItem>
          )}
        </Select>
      )}
    </section>
  );
}