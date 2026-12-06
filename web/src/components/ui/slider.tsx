'use client';

import {
  Label as AriaLabel,
  Slider as AriaSlider,
  SliderOutput,
  SliderThumb,
  SliderTrack,
  type SliderProps as AriaSliderProps,
} from 'react-aria-components';
import { cn, focusRing } from './cn';

export interface SliderProps extends Omit<AriaSliderProps<number>, 'className' | 'children'> {
  label: string;
  className?: string;
}

/** Single-thumb slider with the formatted value beside the label. Arrow, Home, End and Page keys work. */
export function Slider({ label, className, ...props }: SliderProps) {
  return (
    <AriaSlider {...props} className={cn('flex w-full flex-col gap-2', className)}>
      <div className="flex justify-between text-xs">
        <AriaLabel className="font-medium text-fg-secondary">{label}</AriaLabel>
        <SliderOutput className="text-fg tabular-nums" />
      </div>
      <SliderTrack className="relative flex h-5 w-full items-center">
        {({ state }) => (
          <>
            <div aria-hidden="true" className="absolute h-1 w-full rounded-full bg-layer-3" />
            <div
              aria-hidden="true"
              className="absolute h-1 rounded-full bg-(--ui-btn)"
              style={{ width: `${state.getThumbPercent(0) * 100}%` }}
            />
            <SliderThumb
              className={cn(
                'top-1/2 size-4 rounded-full border-2 border-(--ui-btn) bg-layer',
                'data-[dragging]:bg-(--ui-btn) data-[disabled]:border-border-strong',
                focusRing,
              )}
            />
          </>
        )}
      </SliderTrack>
    </AriaSlider>
  );
}
