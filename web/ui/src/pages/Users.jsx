import { useEffect, useState } from 'react'
import { Navigate, useOutletContext } from 'react-router-dom'
import { api, asList } from '../api'
import { Btn, Icon } from '../components/Icons'
import Modal from '../components/Modal'
import ChangePassword from '../components/ChangePassword'
import { useConfirm } from '../components/Confirm'

const ROLES = [
  { id: 'admin', label: 'admin', hint: 'Full control · manage users' },
  { id: 'operator', label: 'operator', hint: 'Mutate guests and storage' },
  { id: 'viewer', label: 'viewer', hint: 'Read only' },
]

function RolePills({ value, onChange }) {
  return (
    <div className="role-pills">
      {ROLES.map((role) => (
        <button
          key={role.id}
          type="button"
          className={`role-pill${value === role.id ? ' active' : ''}`}
          onClick={() => onChange(role.id)}
        >
          <strong>{role.label}</strong>
          <span>{role.hint}</span>
        </button>
      ))}
    </div>
  )
}

export default function Users() {
  const { user } = useOutletContext()
  const confirm = useConfirm()
  const [users, setUsers] = useState([])
  const [error, setError] = useState('')
  const [createOpen, setCreateOpen] = useState(false)
  const [editUser, setEditUser] = useState(null)
  const [passwordUser, setPasswordUser] = useState(null)
  const [form, setForm] = useState({ username: '', password: '', role: 'operator' })
  const [editForm, setEditForm] = useState({ username: '', role: 'operator' })
  const [busy, setBusy] = useState(false)

  async function refresh() {
    try {
      setUsers(asList(await api('/v1/users')))
      setError('')
    } catch (err) {
      if (err.status !== 401) setError(err.message || String(err))
    }
  }

  useEffect(() => {
    if (user?.role === 'admin') refresh()
  }, [user?.role])

  if (user && user.role !== 'admin') {
    return <Navigate to="/dc/summary" replace />
  }

  async function createUser(e) {
    e.preventDefault()
    setBusy(true)
    try {
      await api('/v1/users', { method: 'POST', body: form })
      setForm({ username: '', password: '', role: 'operator' })
      setCreateOpen(false)
      await refresh()
    } catch (err) {
      setError(err.message || String(err))
    } finally {
      setBusy(false)
    }
  }

  async function saveUser(e) {
    e.preventDefault()
    if (!editUser) return
    setBusy(true)
    try {
      const body = {}
      const nextName = editForm.username.trim()
      if (nextName && nextName !== editUser.username) body.username = nextName
      if (editForm.role !== editUser.role) body.role = editForm.role
      if (!body.username && !body.role) {
        setEditUser(null)
        return
      }
      await api(`/v1/users/${editUser.id}`, { method: 'PATCH', body })
      setEditUser(null)
      await refresh()
    } catch (err) {
      setError(err.message || String(err))
    } finally {
      setBusy(false)
    }
  }

  function openEdit(u) {
    setEditForm({ username: u.username, role: u.role })
    setEditUser(u)
  }

  return (
    <div className="dash-page">
      <div className="page-head">
        <div>
          <h1>
            <Icon name="users" size={20} />
            Admin
          </h1>
          <p className="dash-lead muted">
            Manage control-plane users. Only admins can open this page.
          </p>
        </div>
        <Btn icon="plus" onClick={() => setCreateOpen(true)}>
          Add user
        </Btn>
      </div>
      {error && (
        <div className="banner danger">
          {error}
          <button type="button" className="banner-dismiss" onClick={() => setError('')}>
            ×
          </button>
        </div>
      )}
      <section className="card table-card">
        {users.length === 0 ? (
          <p className="muted">No users returned.</p>
        ) : (
          <div className="table-shell">
            <table>
              <thead>
                <tr>
                  <th>Username</th>
                  <th>Role</th>
                  <th />
                </tr>
              </thead>
              <tbody>
                {users.map((u) => (
                  <tr key={u.id}>
                    <td>
                      {u.username}
                      {u.id === user?.id ? <span className="muted"> (you)</span> : null}
                    </td>
                    <td>
                      <span className="badge">{u.role}</span>
                    </td>
                    <td className="col-actions">
                      <div className="row-actions">
                        <Btn icon="pencil" variant="secondary" onClick={() => openEdit(u)}>
                          Edit
                        </Btn>
                        <Btn
                          icon="key"
                          variant="secondary"
                          onClick={() => setPasswordUser(u)}
                        >
                          Password
                        </Btn>
                        {u.id !== user?.id && (
                          <Btn
                            icon="trash"
                            variant="danger"
                            onClick={async () => {
                              const ok = await confirm({
                                title: 'Delete user',
                                message: `Remove ${u.username}?`,
                                confirmLabel: 'Delete',
                              })
                              if (!ok) return
                              try {
                                await api(`/v1/users/${u.id}`, { method: 'DELETE' })
                                await refresh()
                              } catch (err) {
                                setError(err.message || String(err))
                              }
                            }}
                          >
                            Delete
                          </Btn>
                        )}
                      </div>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </section>

      {passwordUser && (
        passwordUser.id === user?.id ? (
          <ChangePassword onClose={() => setPasswordUser(null)} />
        ) : (
          <ChangePassword
            userId={passwordUser.id}
            username={passwordUser.username}
            onClose={() => setPasswordUser(null)}
          />
        )
      )}

      {createOpen && (
        <Modal
          title="Add user"
          onClose={() => setCreateOpen(false)}
          footer={
            <>
              <button type="button" className="secondary" onClick={() => setCreateOpen(false)}>
                Cancel
              </button>
              <button type="submit" form="create-user" disabled={busy}>
                Create
              </button>
            </>
          }
        >
          <form id="create-user" onSubmit={createUser}>
            <div className="field">
              <label htmlFor="user-name">Username</label>
              <input
                id="user-name"
                required
                autoComplete="off"
                value={form.username}
                onChange={(e) => setForm({ ...form, username: e.target.value })}
              />
            </div>
            <div className="field">
              <label htmlFor="user-pass">Password</label>
              <input
                id="user-pass"
                type="password"
                required
                autoComplete="new-password"
                value={form.password}
                onChange={(e) => setForm({ ...form, password: e.target.value })}
              />
            </div>
            <p className="wizard-section-title">Role</p>
            <RolePills value={form.role} onChange={(role) => setForm({ ...form, role })} />
          </form>
        </Modal>
      )}

      {editUser && (
        <Modal
          title={`Edit ${editUser.username}`}
          onClose={() => setEditUser(null)}
          footer={
            <>
              <button type="button" className="secondary" onClick={() => setEditUser(null)}>
                Cancel
              </button>
              <button type="submit" form="edit-user" disabled={busy}>
                Save
              </button>
            </>
          }
        >
          <form id="edit-user" onSubmit={saveUser}>
            <div className="field">
              <label htmlFor="edit-user-name">Username</label>
              <input
                id="edit-user-name"
                required
                autoComplete="off"
                value={editForm.username}
                onChange={(e) => setEditForm({ ...editForm, username: e.target.value })}
              />
            </div>
            <p className="wizard-section-title">Role</p>
            <RolePills
              value={editForm.role}
              onChange={(role) => setEditForm({ ...editForm, role })}
            />
          </form>
        </Modal>
      )}
    </div>
  )
}
