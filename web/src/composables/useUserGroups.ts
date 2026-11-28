import { ref } from 'vue'
import * as api from '../api/addressBook'
import { useAsyncTask } from './useAsyncTask'

export function useUserGroups(task = useAsyncTask(), client = api) {
  const groups = ref<api.GroupItem[]>([])
  const showGroupModal = ref(false)
  const selectedUserForGroups = ref<api.UserItem | null>(null)
  const userGroups = ref<number[]>([])

  async function openGroupModal(user: api.UserItem) {
    await task.run(async () => {
      const [available, memberships] = await Promise.all([client.getGroups(), client.getUserGroups(user.id)])
      groups.value = available.data
      userGroups.value = memberships.data.map(g => g.id)
      selectedUserForGroups.value = user
      showGroupModal.value = true
    })
  }

  async function saveUserGroups() {
    const user = selectedUserForGroups.value
    if (!user) return
    await task.run(async () => {
      await client.updateUserGroups(user.id, [...userGroups.value])
      showGroupModal.value = false
      selectedUserForGroups.value = null
    })
  }

  return { ...task, groups, showGroupModal, selectedUserForGroups, userGroups, openGroupModal, saveUserGroups }
}
