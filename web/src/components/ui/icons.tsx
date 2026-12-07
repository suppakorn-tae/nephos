import type { SVGProps } from 'react';

/** Small 16 px line icons (currentColor). Decorative: always `aria-hidden`. */
function Icon({ children, ...props }: SVGProps<SVGSVGElement>) {
  return (
    <svg
      width={16}
      height={16}
      viewBox="0 0 16 16"
      fill="none"
      stroke="currentColor"
      strokeWidth={1.5}
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
      focusable="false"
      {...props}
    >
      {children}
    </svg>
  );
}

export const ChevronDownIcon = (p: SVGProps<SVGSVGElement>) => (
  <Icon {...p}>
    <path d="m4 6 4 4 4-4" />
  </Icon>
);
export const ChevronUpIcon = (p: SVGProps<SVGSVGElement>) => (
  <Icon {...p}>
    <path d="m4 10 4-4 4 4" />
  </Icon>
);
export const CheckIcon = (p: SVGProps<SVGSVGElement>) => (
  <Icon {...p}>
    <path d="m3.5 8.5 3 3 6-7" />
  </Icon>
);
export const CloseIcon = (p: SVGProps<SVGSVGElement>) => (
  <Icon {...p}>
    <path d="m4 4 8 8M12 4l-8 8" />
  </Icon>
);
export const MoreIcon = (p: SVGProps<SVGSVGElement>) => (
  <Icon {...p} fill="currentColor" stroke="none">
    <circle cx="8" cy="3.5" r="1.25" />
    <circle cx="8" cy="8" r="1.25" />
    <circle cx="8" cy="12.5" r="1.25" />
  </Icon>
);
export const PlusIcon = (p: SVGProps<SVGSVGElement>) => (
  <Icon {...p}>
    <path d="M8 3v10M3 8h10" />
  </Icon>
);
export const MinusIcon = (p: SVGProps<SVGSVGElement>) => (
  <Icon {...p}>
    <path d="M3 8h10" />
  </Icon>
);

/** Spinner arc; only ever shown inside a button that is working, or a "starting" status. */
export const SpinnerIcon = (p: SVGProps<SVGSVGElement>) => (
  <Icon
    {...p}
    className={`motion-safe:animate-[ui-spin_0.9s_linear_infinite] ${p.className ?? ''}`}
  >
    <path d="M8 2a6 6 0 1 0 6 6" />
  </Icon>
);

/* Status shapes: differ by form, not only colour (WCAG 1.4.1). */
export const StatusCheckIcon = (p: SVGProps<SVGSVGElement>) => (
  <Icon {...p} stroke="none" fill="currentColor">
    <circle cx="8" cy="8" r="7" />
    <path
      d="m4.8 8.2 2.1 2.1 4.3-4.6"
      stroke="var(--ui-status-glyph, #fff)"
      strokeWidth={1.6}
      fill="none"
    />
  </Icon>
);
export const StatusHollowIcon = (p: SVGProps<SVGSVGElement>) => (
  <Icon {...p}>
    <circle cx="8" cy="8" r="6" />
  </Icon>
);
export const StatusWarningIcon = (p: SVGProps<SVGSVGElement>) => (
  <Icon {...p} stroke="none" fill="currentColor">
    <path d="M8 1.5 15 14H1z" />
    <path
      d="M8 6v4M8 11.7v.1"
      stroke="var(--ui-status-glyph, #fff)"
      strokeWidth={1.6}
      fill="none"
    />
  </Icon>
);
export const StatusCrossIcon = (p: SVGProps<SVGSVGElement>) => (
  <Icon {...p} stroke="none" fill="currentColor">
    <circle cx="8" cy="8" r="7" />
    <path
      d="m5.5 5.5 5 5M10.5 5.5l-5 5"
      stroke="var(--ui-status-glyph, #fff)"
      strokeWidth={1.6}
      fill="none"
    />
  </Icon>
);
export const StatusDisabledIcon = (p: SVGProps<SVGSVGElement>) => (
  <Icon {...p}>
    <circle cx="8" cy="8" r="6" />
    <path d="M4 12 12 4" />
  </Icon>
);

<<<<<<< HEAD
export const KeyIcon = (p: SVGProps<SVGSVGElement>) => (
  <Icon {...p}>
    <path d="M10 4V2a2 2 0 0 0-2-2H6a2 2 0 0 0-2 2v2M14 4v10a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V4" />
    <path d="M8 10v4" />
    <path d="M6 14h4" />
  </Icon>
);

export const CopyIcon = (p: SVGProps<SVGSVGElement>) => (
  <Icon {...p}>
    <rect x="8" y="2" width="6" height="12" rx="1" />
    <path d="M4 14V6a2 2 0 0 1 2-2h8a2 2 0 0 1 2 2v8" />
=======
export const GlobeIcon = (p: SVGProps<SVGSVGElement>) => (
  <Icon {...p}>
    <circle cx="8" cy="8" r="6" />
    <path d="M8 2v12M2 8h12" />
    <path d="M12 8a4 4 0 0 1 0 8" />
  </Icon>
);

export const EyeIcon = (p: SVGProps<SVGSVGElement>) => (
  <Icon {...p}>
    <path d="M2 8a5 5 0 0 1 10 0 5 5 0 0 0 10 0" />
    <circle cx="8" cy="8" r="3" />
  </Icon>
);

export const EyeOffIcon = (p: SVGProps<SVGSVGElement>) => (
  <Icon {...p}>
    <path d="M2 8a5 5 0 0 1 10 0 5 5 0 0 0 10 0" />
    <path d="M14 14 2 2" />
    <circle cx="8" cy="8" r="3" />
  </Icon>
);

export const EditIcon = (p: SVGProps<SVGSVGElement>) => (
  <Icon {...p}>
    <path d="M12 3l3 3-7 7H3v-4l7-7z" />
    <path d="M3 13V8h5" />
>>>>>>> origin/main
  </Icon>
);

export const TrashIcon = (p: SVGProps<SVGSVGElement>) => (
  <Icon {...p}>
<<<<<<< HEAD
    <path d="M3 4h10M5 4v10a2 2 0 0 0 2 2h4a2 2 0 0 0 2-2V4M7 4l1 10M11 4l-1 10" />
=======
    <path d="M3 5h10" />
    <path d="M5 5v10a2 2 0 0 0 2 2h4a2 2 0 0 0 2-2V5" />
    <path d="M8 11v4M12 11v4" />
  </Icon>
);

export const KeyIcon = (p: SVGProps<SVGSVGElement>) => (
  <Icon {...p}>
    <circle cx="5" cy="11" r="3" />
    <path d="M8 11h6v-2H8z" />
    <path d="M11 9V5" />
  </Icon>
);

export const UserIcon = (p: SVGProps<SVGSVGElement>) => (
  <Icon {...p}>
    <circle cx="8" cy="5" r="3" />
    <path d="M3 14c0-3 2.5-5 5-5s5 2 5 5" />
  </Icon>
);

export const LockIcon = (p: SVGProps<SVGSVGElement>) => (
  <Icon {...p}>
    <rect x="3" y="7" width="10" height="7" rx="2" />
    <path d="M8 7V4a3 3 0 0 1 6 0v3" />
  </Icon>
);

export const AlertCircleIcon = (p: SVGProps<SVGSVGElement>) => (
  <Icon {...p}>
    <circle cx="8" cy="8" r="6" />
    <path d="M8 4v4M8 10v.01" />
  </Icon>
);

export const UsersIcon = (p: SVGProps<SVGSVGElement>) => (
  <Icon {...p}>
    <path d="M17 21v-2a4 4 0 0 0-4-4H5a4 4 0 0 0-4 4v2" />
    <circle cx="9" cy="7" r="4" />
    <path d="M23 21v-2a4 4 0 0 0-3-3.87" />
    <path d="M16 3.13a4 4 0 0 1 0 7.75" />
>>>>>>> origin/main
  </Icon>
);
