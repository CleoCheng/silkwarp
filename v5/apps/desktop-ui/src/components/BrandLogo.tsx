import React from 'react';

interface BrandLogoProps {
  size?: number;
}

export const BrandLogo: React.FC<BrandLogoProps> = ({ size = 36 }) => (
  <svg
    width={size}
    height={size}
    viewBox="0 0 64 64"
    fill="none"
    xmlns="http://www.w3.org/2000/svg"
    aria-label="SilkWarp v5"
  >
    <defs>
      <linearGradient id="sw5-bg" x1="4" y1="4" x2="60" y2="60" gradientUnits="userSpaceOnUse">
        <stop offset="0%" stopColor="#38BDF8" />
        <stop offset="100%" stopColor="#2563EB" />
      </linearGradient>
    </defs>
    <rect width="64" height="64" rx="16" fill="url(#sw5-bg)" />
    <path
      d="M17 44C23.5 26 32.5 21 47 20C40.5 38 31.5 43 17 44Z"
      fill="#FFFFFF"
      fillOpacity="0.94"
    />
    <circle cx="44" cy="21" r="4.5" fill="#E0F2FE" />
  </svg>
);
