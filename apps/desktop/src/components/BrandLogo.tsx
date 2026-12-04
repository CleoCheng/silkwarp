import { useId } from "react";

interface BrandLogoProps {
  size?: number;
  className?: string;
}

/**
 * Vector SilkWarp emblem matching the packaged Windows application icon:
 * dark obsidian squircle with twin sky-cyan-to-blue warp ribbons.
 */
export function BrandLogo({ size = 36, className = "" }: BrandLogoProps) {
  const uid = useId().replace(/:/g, "");
  const bgId = `sw-bg-${uid}`;
  const waveTopId = `sw-wt-${uid}`;
  const waveBotId = `sw-wb-${uid}`;

  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 64 64"
      fill="none"
      xmlns="http://www.w3.org/2000/svg"
      className={`shrink-0 ${className}`}
      aria-hidden="true"
    >
      <defs>
        <linearGradient id={bgId} x1="6" y1="4" x2="58" y2="60" gradientUnits="userSpaceOnUse">
          <stop offset="0%" stopColor="#12213d" />
          <stop offset="55%" stopColor="#0b1326" />
          <stop offset="100%" stopColor="#070d1c" />
        </linearGradient>
        <linearGradient id={waveTopId} x1="12" y1="22" x2="52" y2="28" gradientUnits="userSpaceOnUse">
          <stop offset="0%" stopColor="#67e8f9" />
          <stop offset="52%" stopColor="#38bdf8" />
          <stop offset="100%" stopColor="#3b82f6" />
        </linearGradient>
        <linearGradient id={waveBotId} x1="12" y1="36" x2="52" y2="42" gradientUnits="userSpaceOnUse">
          <stop offset="0%" stopColor="#38bdf8" />
          <stop offset="55%" stopColor="#2563eb" />
          <stop offset="100%" stopColor="#6366f1" />
        </linearGradient>
      </defs>

      <rect x="2" y="2" width="60" height="60" rx="16" fill={`url(#${bgId})`} />
      <rect x="2.75" y="2.75" width="58.5" height="58.5" rx="15.25" stroke="#38bdf8" strokeOpacity="0.32" strokeWidth="1.5" />

      {/* Top luminous silk ribbon */}
      <path
        d="M13 28.5C18.5 18.5 27 17.5 34.5 24.5C41 30.5 47 28 51.5 20.5"
        stroke={`url(#${waveTopId})`}
        strokeWidth="5.2"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
      {/* Lower warp ribbon */}
      <path
        d="M12.5 42C17.5 33 24 31.5 31.5 38C39 44.5 46 42.5 51.5 34"
        stroke={`url(#${waveBotId})`}
        strokeWidth="5.2"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
      {/* Precision pulse dot */}
      <circle cx="50.5" cy="20.5" r="2.7" fill="#bae6fd" />
    </svg>
  );
}
