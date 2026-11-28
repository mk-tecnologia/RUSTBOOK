import { createRouter, createWebHistory } from 'vue-router'
import { useAuthStore } from '../stores/auth'

const router = createRouter({
  history: createWebHistory(),
  routes: [
    {
      path: '/login',
      name: 'login',
      component: () => import('../views/LoginView.vue'),
      meta: { public: true },
    },
    {
      path: '/',
      component: () => import('../components/layout/AppLayout.vue'),
      children: [
        { path: 'server-settings', name: 'server-settings', component: () => import('../views/ServerSettingsView.vue'), meta: { admin: true } },
        { path: 'client-setup', name: 'client-setup', component: () => import('../views/ClientSetupView.vue') },
        {
          path: '',
          name: 'dashboard',
          component: () => import('../views/DashboardView.vue'),
        },
        {
          path: 'address-book',
          name: 'address-book',
          component: () => import('../views/AddressBookView.vue'),
        },
        {
          path: 'users',
          name: 'users',
          component: () => import('../views/UsersView.vue'),
          meta: { admin: true },
        },
        {
          path: 'groups',
          name: 'groups',
          redirect: { path: '/users', query: { tab: 'groups' } },
          meta: { admin: true },
        },
        {
          path: 'audit-log',
          name: 'audit-log',
          component: () => import('../views/AuditLogView.vue'),
          meta: { admin: true },
        },
      ],
    },
  ],
})

router.beforeEach(async (to) => {
  const auth = useAuthStore()
  if (auth.isAuthenticated) {
    try { await auth.refresh() } catch { auth.clearSession() }
  }
  if (to.meta.admin && auth.isAuthenticated && !auth.isAdmin) {
    return { name: 'dashboard' }
  }
  if (!to.meta.public && !auth.isAuthenticated) {
    return { name: 'login' }
  }
  if (to.name === 'login' && auth.isAuthenticated) {
    return { name: 'dashboard' }
  }
})

export default router
