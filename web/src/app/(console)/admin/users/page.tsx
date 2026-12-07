// Admin users page: list, create, edit, reset password.

import { createNephosClient } from '@/api/client';
import { UsersTable } from './users-table';

export const dynamic = 'force-dynamic';

async function loadUsers() {
  const client = createNephosClient();
  const { data, error } = await client.GET('/api/admin/users');
  if (error) throw new Error(error.error);
  return data ?? [];
}

export default async function UsersPage() {
  const users = await loadUsers();
  return <UsersTable initialUsers={users} />;
}
