import assert from 'node:assert/strict'
import { after, test } from 'node:test'
import { createServer } from 'vite'
import { createSSRApp } from 'vue'
import { renderToString } from 'vue/server-renderer'
import { createRouter, createMemoryHistory } from 'vue-router'

const server = await createServer({ server: { middlewareMode: true, hmr: false, ws: false }, appType: 'custom', optimizeDeps: { noDiscovery: true, include: [] } })
after(() => server.close())
const { useUserGroups } = await server.ssrLoadModule('/src/composables/useUserGroups.ts')
const { default: Users } = await server.ssrLoadModule('/src/views/UsersView.vue')
const user = { id: 2, username: 'operator' }
const group = { id: 1, name: 'Support', note: '', created_at: '' }
const client = () => ({
  getGroups: async () => ({ data: [group] }),
  getUserGroups: async () => ({ data: [group] }),
  updateUserGroups: async (_id: number, _ids: number[]) => {},
})

test('failed membership loading never opens an empty editable dialog', async () => {
  const api = client()
  api.getUserGroups = async () => { throw new Error('Load failed') }
  const state = useUserGroups(undefined, api)
  await state.openGroupModal(user)
  assert.equal(state.showGroupModal.value, false)
  assert.equal(state.selectedUserForGroups.value, null)
  assert.equal(state.error.value, 'Load failed')
})

test('overlapping user selections cannot mix users and memberships', async () => {
  let release!: () => void
  const gate = new Promise<void>(resolve => { release = resolve })
  const api = client()
  api.getUserGroups = async () => { await gate; return { data: [group] } }
  const state = useUserGroups(undefined, api)
  const first = state.openGroupModal(user)
  await state.openGroupModal({ id: 3, username: 'other' })
  assert.equal(state.pending.value, true)
  release(); await first
  assert.equal(state.selectedUserForGroups.value.id, 2)
  assert.deepEqual(state.userGroups.value, [1])
})

test('failed saving preserves selections, exposes the error and supports retry', async () => {
  const api = client()
  const writes: unknown[] = []
  api.updateUserGroups = async () => { throw new Error('Save failed') }
  const state = useUserGroups(undefined, api)
  await state.openGroupModal(user)
  await state.saveUserGroups()
  assert.equal(state.showGroupModal.value, true)
  assert.equal(state.error.value, 'Save failed')
  assert.deepEqual(state.userGroups.value, [1])
  api.updateUserGroups = async (id, ids) => { writes.push([id, ids]) }
  state.userGroups.value = []
  await state.saveUserGroups()
  assert.deepEqual(writes, [[2, []]])
  assert.equal(state.showGroupModal.value, false)
})

test('centralized page renders users and groups as separate navigable sections', async () => {
  for (const [path, expected, absent] of [
    ['/users', 'Add User', 'Add User Group'],
    ['/users?tab=groups', 'Add User Group', 'No users found'],
  ]) {
    const router = createRouter({ history: createMemoryHistory(), routes: [{ path: '/users', component: Users }] })
    await router.push(path); await router.isReady()
    const app = createSSRApp(Users); app.use(router)
    const html = await renderToString(app)
    assert.ok(html.includes('aria-label="User management"'))
    assert.equal((html.match(/<h1\b/g) || []).length, 1)
    assert.equal((html.match(/aria-current="page"/g) || []).length, 1)
    const nav = html.match(/<nav\b[^>]*>[\s\S]*?<\/nav>/)?.[0] || ''
    assert.equal((nav.match(/<a\b/g) || []).length, 2)
    assert.ok(!nav.includes('<button'))
    assert.ok(nav.includes('management-tab-active'))
    assert.ok(html.includes(expected))
    assert.ok(!html.includes(absent))
    assert.ok(html.includes('overflow-x-auto'))
  }
})
