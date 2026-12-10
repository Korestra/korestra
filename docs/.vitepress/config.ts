// SPDX-License-Identifier: Apache-2.0
import { defineConfig } from 'vitepress'

export default defineConfig({
  title: 'Korestra',
  description:
    'Evidence-backed project memory with exact-quote citations, conflict review, and authenticated MCP.',

  // Use base: '/' for custom domain deployment (https://docs.korestra.com).
  // Switch to base: '/korestra/' if deploying to https://korestra.github.io/korestra/.
  base: '/',

  cleanUrls: true,
  ignoreDeadLinks: false,
  srcExclude: ['**/node_modules/**'],

  // Serve docs/connectors/README.md at /connectors/ cleanly alongside GitHub browsing.
  rewrites: {
    'connectors/README.md': 'connectors/index.md',
  },

  themeConfig: {
    search: {
      provider: 'local',
    },

    nav: [
      { text: 'Get Started', link: '/getting-started' },
      { text: 'Architecture', link: '/architecture' },
      { text: 'Connectors', link: '/connectors/' },
      { text: 'MCP', link: '/mcp' },
      { text: 'Configuration', link: '/configuration' },
      { text: 'Team Setup', link: '/team-setup' },
    ],

    sidebar: [
      {
        text: 'Getting Started',
        items: [
          { text: 'Overview', link: '/' },
          { text: 'Quickstart', link: '/getting-started' },
          { text: 'Architecture', link: '/architecture' },
          { text: 'Configuration (Database)', link: '/configuration' },
          { text: 'Environment Variables', link: '/environment-variables' },
          { text: 'Troubleshooting & FAQ', link: '/troubleshooting' },
        ],
      },
      {
        text: 'Connectors',
        items: [
          { text: 'Overview', link: '/connectors/' },
          { text: 'GitHub', link: '/connectors/github' },
          { text: 'Jira & Confluence', link: '/connectors/atlassian' },
          { text: 'Slack', link: '/connectors/slack' },
          { text: 'Google Drive & Chat', link: '/connectors/google' },
        ],
      },
      {
        text: 'MCP & Deployment',
        items: [
          { text: 'MCP Server', link: '/mcp' },
          { text: 'Team Setup', link: '/team-setup' },
          { text: 'Extending Korestra', link: '/extending' },
        ],
      },
      {
        text: 'Design',
        items: [
          { text: 'Agent Loop', link: '/design/agent-loop' },
          { text: 'Verified Quotes', link: '/design/verified-quotes' },
          { text: 'Conflicts', link: '/design/conflicts' },
          { text: 'Memory & References', link: '/design/memory-and-references' },
          { text: 'Own Words', link: '/design/own-words' },
          { text: 'Prompt Caching', link: '/design/prompt-caching' },
        ],
      },
    ],

    socialLinks: [{ icon: 'github', link: 'https://github.com/Korestra/korestra' }],

    editLink: {
      pattern: 'https://github.com/Korestra/korestra/edit/main/docs/:path',
      text: 'Edit this page on GitHub',
    },

    footer: {
      message: 'Released under the Apache-2.0 License.',
      copyright: 'Copyright © 2026 The Korestra Authors',
    },
  },
})
