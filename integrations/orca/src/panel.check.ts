// `orca plugin check` draws the panel once for each state.
import { defineCheck } from 'orca/testing'
import { views } from '../test/views.ts'

export default defineCheck(
  Object.fromEntries(Object.entries(views).map(([name, view]) => [name, { requests: { 'view.get': view } }]))
)
