import { defineConfig } from 'vitepress'

// GitHub Pages hosting: https://maxylev.github.io/gra/
const base = process.env.DOCS_BASE || '/gra/'

export default defineConfig({
  lang: 'en-US',
  title: 'gra',
  description:
    'Instagram → Telegram bridge daemon: track accounts, download new posts & stories, deliver them to your chat',
  base,
  head: [
    ['link', { rel: 'icon', type: 'image/svg+xml', href: `${base}favicon.svg` }],
    ['link', { rel: 'icon', type: 'image/png', sizes: '192x192', href: `${base}favicon.png` }],
    ['link', { rel: 'shortcut icon', href: `${base}favicon.ico` }],
    ['meta', { name: 'theme-color', content: '#833AB4' }],
  ],
  themeConfig: {
    logo: { light: '/logo.svg', dark: '/logo.svg', alt: 'gra logo' },
    nav: [
      { text: 'Guide', link: '/guide/quick-start' },
      { text: 'Configuration', link: '/guide/configuration' },
      { text: 'Bot usage', link: '/guide/bot-usage' },
      { text: 'GitHub', link: 'https://github.com/maxylev/gra' },
    ],
    sidebar: {
      '/guide/': [
        {
          text: 'Guide',
          items: [
            { text: 'Quick start', link: '/guide/quick-start' },
            { text: 'Bot usage', link: '/guide/bot-usage' },
            { text: 'Configuration', link: '/guide/configuration' },
            { text: 'CLI & admin', link: '/guide/cli' },
            { text: 'Docker', link: '/guide/docker' },
            { text: 'Architecture', link: '/guide/architecture' },
            { text: 'FAQ & security', link: '/guide/faq' },
          ],
        },
      ],
    },
    socialLinks: [{ icon: 'github', link: 'https://github.com/maxylev/gra' }],
    footer: {
      message: 'Released under the MIT License. Not affiliated with Instagram or Meta.',
      copyright: 'Copyright © 2026 gra contributors',
    },
    search: { provider: 'local' },
    lastUpdated: true,
  },
})
