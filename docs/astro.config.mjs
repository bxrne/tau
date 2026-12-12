// @ts-check
import { defineConfig } from 'astro/config';
import starlight from '@astrojs/starlight';

async function latestVersion(url, pick) {
  try {
    const res = await fetch(url, {
      headers: { 'User-Agent': 'tau-docs (https://tau.bxrne.com)' },
      signal: AbortSignal.timeout(5000),
    });
    if (!res.ok) return null;
    return pick(await res.json()) ?? null;
  } catch {
    return null;
  }
}

const pypiVersion = await latestVersion('https://pypi.org/pypi/taudb/json', (j) => j?.info?.version);
const cratesVersion = await latestVersion(
  'https://crates.io/api/v1/crates/libtau',
  (j) => j?.crate?.max_stable_version,
);

// https://astro.build/config
export default defineConfig({
  site: 'https://tau.bxrne.com',
  redirects: {
    '/tutorial/': '/tutorials/',
    '/examples/': '/tutorials/',
  },
  markdown: {
    expressiveCode: {
      themes: ['min-dark', 'min-light'],
    },
  },
  integrations: [
    starlight({
      title: 'tau',
      description:
        'Tau is an embeddable bitemporal time-series engine for Rust and Python. Corrections are appends; nothing is overwritten.',
      favicon: '/favicon.svg',
      logo: { src: './src/assets/logo.svg', alt: 'Tau' },
      social: [
        {
          icon: 'github',
          label: 'GitHub',
          href: 'https://github.com/bxrne/tau',
        },
      ],
      editLink: {
        baseUrl: 'https://github.com/bxrne/tau/edit/master/docs/',
      },
      customCss: ['./src/styles/custom.css'],
      sidebar: [
        {
          label: 'Start here',
          items: [
            { label: 'Quickstart', slug: 'quickstart' },
            { label: 'Tutorials', slug: 'tutorials' },
          ],
        },
        {
          label: 'Concepts',
          items: [
            { label: 'Overview', slug: 'concepts/overview' },
            { label: 'How it works', slug: 'concepts/how-it-works' },
            { label: 'Distribution', slug: 'concepts/distribution' },
            { label: 'Signing', slug: 'concepts/signing' },
          ],
        },
        {
          label: 'Reference',
          items: [
            { label: 'Python Reference', slug: 'python' },
            { label: 'Rust Reference', slug: 'rust' },
          ],
        },
        {
          label: 'Packages',
          items: [
            {
              label: pypiVersion ? `PyPI taudb ${pypiVersion}` : 'PyPI taudb',
              link: 'https://pypi.org/project/taudb/',
              attrs: { target: '_blank', rel: 'noopener noreferrer' },
            },
            {
              label: cratesVersion ? `crates.io libtau ${cratesVersion}` : 'crates.io libtau',
              link: 'https://crates.io/crates/libtau',
              attrs: { target: '_blank', rel: 'noopener noreferrer' },
            },
            {
              label: 'GitHub',
              link: 'https://github.com/bxrne/tau',
              attrs: { target: '_blank', rel: 'noopener noreferrer' },
            },
          ],
        },
      ],
    }),
  ],
});
