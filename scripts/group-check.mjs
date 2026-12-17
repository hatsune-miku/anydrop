import assert from 'node:assert/strict'
import { chromium } from 'playwright'

import { epoch, installMock, snapshot } from '../tests/visual/fixture.mjs'

const browser = await chromium.launch()
try {
  const page = await browser.newPage({ viewport: { width: 1060, height: 770 } })
  page.setDefaultTimeout(5000)
  const errors = []
  page.on('pageerror', (error) => errors.push(error.message))
  const snap = snapshot(false)
  snap.settings.crossGroupEnabled = true
  const peer = {
    name: 'other:8:abcd',
    label: '客厅电脑',
    hosts: ['192.0.2.123'],
    identity: { group: 8, device: 'remote', session: 'a'.repeat(32) },
  }
  snap.otherPeers = [peer]
  await page.addInitScript(installMock, { snap, label: 'main', platform: 'Win32', now: epoch })
  await page.goto(process.env.VISUAL_URL || 'http://127.0.0.1:1420')
  await page.getByText('群发剪贴板', { exact: true }).waitFor()
  assert.equal(await page.getByText(peer.label).count(), 0)
  await page.locator('.group-toggle').click()
  await page.getByText(peer.label, { exact: true }).click()
  assert.equal(await page.getByText('群发剪贴板', { exact: true }).count(), 0)
  await page.getByText('发送文本', { exact: true }).click()
  const editor = page.getByRole('textbox', { name: '文本内容' })
  assert.equal(await editor.inputValue(), '')
  await editor.fill('只发送这段文字')
  const calls = () => page.evaluate(() => window.__testCalls.filter(({ cmd }) => cmd.startsWith('send_')))
  assert.deepEqual(await calls(), [])
  await page.getByRole('button', { name: '确认发送', exact: true }).click()
  assert.deepEqual(await calls(), [
    { cmd: 'send_group_text', args: { hosts: peer.hosts, selected: peer.identity, text: '只发送这段文字' } },
  ])
  await page.getByText('选择文件', { exact: true }).click()
  await page.getByText('发送到 客厅电脑 · 频段 008').waitFor()
  assert.equal((await calls()).length, 1)
  await page.getByRole('button', { name: '确认发送', exact: true }).click()
  const [, files] = await calls()
  assert.equal(files.cmd, 'send_paths')
  assert.equal(files.args.cross, true)
  assert.deepEqual(files.args.selected, peer.identity)
  await page.locator('.group-toggle').click()
  await page.getByText('群发剪贴板', { exact: true }).waitFor()
  assert.deepEqual(errors, [])
  console.log('Group visibility, explicit text selection, separate clipboard action and file confirmation passed')
} finally {
  await browser.close()
}
