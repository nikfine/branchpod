// The panel draws what the worker tells and passes on what a person presses. Whatever comes from branchpod is
// drawn as text by Orca's components; there is no HTML.
import {
  atom,
  Badge,
  Box,
  Button,
  Callout,
  Card,
  Code,
  EmptyState,
  Heading,
  IconButton,
  plugin,
  read,
  Row,
  set,
  Spinner,
  Stack,
  Text,
  Toolbar,
  type PanelContext,
  type Tone
} from 'orca'
import type { Confirmation, Operation, Pod, Port, Service, View } from './protocol.ts'
import { shortPath } from './short-path.ts'

const view = atom<View | null>(null)
/** Why the last press did nothing. */
const trouble = atom<string | null>(null)

/** Which cards a person wants other than they are by themselves, by pod id. Orca keeps it over a restart. Version 1 also
 *  had those that were only put back as they were, and nothing tells them apart. */
const chosen = atom<Record<string, boolean>>('cards', {}, { persist: 'plugin', version: 2, migrate: () => ({}) })

/** The card of the open workspace is expanded by itself, all others are collapsed. */
const isOpen = (now: View, id: string): boolean => id === now.current.pod?.id

/** To put a card back as it is by itself is no choice: it would hold when the pod becomes that of the open workspace.
 *  Forgets the pods that are gone. */
function choose(now: View, id: string, expanded: boolean): void {
  const there = [now.current.pod, ...now.others].flatMap((pod) => (pod && pod.id !== id ? [pod.id] : []))
  const kept = Object.entries(read(chosen)).filter(([one]) => there.includes(one))
  set(chosen, Object.fromEntries(expanded === isOpen(now, id) ? kept : [...kept, [id, expanded]]))
}

/** Longer than the two presses of a double click are apart. */
const DOUBLE_MS = 600
const lastPress = atom<{ place: string; at: number }>({ place: '', at: 0 })

/** Does what a press asks for, and says so if it cannot be done. The first press of a double click may move the cards, so
 *  that the second one lands on another card: that one does nothing. `place` is the id of the pod, or a name of our own;
 *  `null` for what stands above the cards and stays where it is. */
function attempt(place: string | null, action: () => Promise<unknown>): () => Promise<void> {
  return async () => {
    if (place !== null) {
      const last = read(lastPress)
      const at = Date.now()
      if (place !== last.place && Math.abs(at - last.at) < DOUBLE_MS) return
      set(lastPress, { place, at })
    }
    set(trouble, null)
    try {
      await action()
    } catch (error) {
      set(trouble, describe(error))
    }
  }
}

const describe = (error: unknown): string => (error instanceof Error ? error.message : String(error))
const show = async (request: Promise<View>): Promise<void> => set(view, await request)

export function setup(ctx: PanelContext): void {
  ctx.subscriptions.push(plugin.on('view.changed', (now) => set(view, now)))
  show(plugin.request('view.get')).catch((error) => set(trouble, describe(error)))
}

const POD_TONES: Record<string, Tone> = {
  healthy: 'success',
  degraded: 'warning',
  busy: 'accent',
  orphaned: 'warning',
  unknown: 'danger'
}
const SERVICE_TONES: Record<string, Tone> = { running: 'success', exited: 'danger', gone: 'danger' }

const TOOL_TITLES: Record<View['tool']['state'], string> = {
  starting: '',
  ready: '',
  missing: 'branchpod is not installed',
  too_old: 'This branchpod is too old',
  schema: 'This branchpod is too new for the plugin',
  failed: 'The pods are not known'
}

/** What a state means and what to do about it, when branchpod gives no hint. */
function explain(pod: Pod): string | null {
  if (pod.state === 'busy') return 'A branchpod command is at work on this pod.'
  if (pod.state === 'orphaned') return 'The worktree is gone, but its pod is still there.'
  if (pod.unfinished !== null) {
    return 'The last command did not finish. The stop button first shows what taking the pod down would delete and run.'
  }
  if (pod.state === 'degraded') return 'Something of this pod does not run. Bringing it up again starts what is missing.'
  return null
}

function OperationResult({ operation, place }: { operation: Operation; place: string }) {
  if (operation.state === 'running') {
    return (
      <Stack gap="xs">
        <Spinner label={operation.title} />
        {operation.details.map((line, i) => (
          <Text key={i} muted size="xs">
            {line}
          </Text>
        ))}
      </Stack>
    )
  }
  return (
    <Callout tone={operation.state === 'failed' ? 'danger' : 'success'} title={operation.title}>
      <Stack gap="xs">
        {operation.details.map((line, i) => (
          <Text key={i} size="xs">
            {line}
          </Text>
        ))}
        <Row>
          <Button
            size="xs"
            variant="ghost"
            onPress={attempt(place, () => plugin.request('operation.dismiss', { path: operation.path }))}
          >
            Dismiss
          </Button>
        </Row>
      </Stack>
    </Callout>
  )
}

/** A text may have 16 KiB, a path hardly more than 300 bytes. */
const FILES_PER_TEXT = 50

/** All of them, however many: nobody is asked to agree to what is not shown. */
function Files({ files }: { files: string[] }) {
  const blocks = Array.from({ length: Math.ceil(files.length / FILES_PER_TEXT) }, (_, i) =>
    files.slice(i * FILES_PER_TEXT, (i + 1) * FILES_PER_TEXT).join('\n')
  )
  return (
    <Box maxHeight={240} scroll="y" gap="xs">
      {blocks.map((block, i) => (
        <Code key={i} block>
          {block}
        </Code>
      ))}
    </Box>
  )
}

function ConfirmDown({ confirm, live }: { confirm: Confirmation; live: boolean }) {
  const { files, commands } = confirm
  return (
    <Callout tone="danger" title={`Take down the pod of ${confirm.name}?`}>
      <Stack gap="sm">
        {confirm.note !== null && (
          <Text size="xs" weight="semibold">
            {confirm.note}
          </Text>
        )}
        <Text size="xs">{confirm.worktree}</Text>
        {files.length > 0 && (
          <Stack gap="xs">
            <Text size="xs">
              {files.length === 1 ? 'This copied file or directory is' : `These ${files.length} copied files and directories are`}{' '}
              deleted from the worktree, with every edit made there:
            </Text>
            <Files files={files} />
          </Stack>
        )}
        {commands.length > 0 && (
          <Text size="xs">
            The teardown of these commands runs. It may delete containers and their data: {commands.join(', ')}.
          </Text>
        )}
        {confirm.warning !== null && (
          <Text size="xs" tone="danger">
            {confirm.warning}
          </Text>
        )}
        {!live && (
          <Text size="xs">
            There are no live events now. If another pod that looks the same is made here before you answer, or in the
            moment before the teardown starts, it is that one that goes, without another question.
            {commands.length > 0 &&
              confirm.warning === null &&
              ' If your terminals use another BRANCHPOD_HOME or another Docker than this plugin, the teardown may delete the containers of the pod there, even if bringing this one up went well.'}
          </Text>
        )}
        <Text size="xs">Its services are stopped. The worktree itself and its branch stay.</Text>
        <Row gap="xs" wrap>
          <Button
            size="xs"
            variant="solid"
            tone="danger"
            onPress={attempt(confirm.pod, () => plugin.request('down.confirm', { question: confirm.id }))}
          >
            Take down {confirm.name}
          </Button>
          <Button size="xs" variant="outline" onPress={attempt(confirm.pod, () => plugin.request('down.cancel'))}>
            Cancel
          </Button>
        </Row>
      </Stack>
    </Callout>
  )
}

function ServiceRow({ pod, service }: { pod: Pod; service: Service }) {
  const state = service.exit === null ? service.state : `${service.state}, ${service.exit}`
  return (
    <Row justify="between" gap="xs">
      <Text size="sm" truncate>
        {service.name}
      </Text>
      <Row gap="xs">
        <Badge tone={SERVICE_TONES[service.state] ?? 'neutral'}>{state}</Badge>
        {pod.workspace && (
          <IconButton
            icon="file-text"
            label={`Open the log of ${service.name} in a terminal`}
            size="xs"
            variant="ghost"
            onPress={attempt(pod.id, () => plugin.request('logs.open', { pod: pod.id, service: service.name }))}
          />
        )}
      </Row>
    </Row>
  )
}

const COPIED_MS = 2000
/** The port that was just copied. */
const copied = atom<{ pod: string; name: string } | null>(null)

async function copyPort(pod: string, { name, port }: Port): Promise<void> {
  set(copied, null)
  try {
    await plugin.request('port.copy', { pod, name })
  } catch (error) {
    throw new Error(`Port ${port} was not copied. ${describe(error)}`)
  }
  const mine = { pod, name }
  set(copied, mine)
  setTimeout(() => {
    if (read(copied) === mine) set(copied, null)
  }, COPIED_MS)
}

/** Only the icon and the color tell that it was copied, so that nothing moves. */
function PortButton({ pod, port }: { pod: Pod; port: Port }) {
  const last = read(copied)
  const done = last?.pod === pod.id && last.name === port.name
  return (
    <Button
      size="xs"
      variant="outline"
      tone={done ? 'success' : 'neutral'}
      icon={done ? 'check' : 'copy'}
      tooltip={`${done ? 'Copied' : 'Copy'} ${port.port}`}
      onPress={attempt(pod.id, () => copyPort(pod.id, port))}
    >
      {port.name} {port.port}
    </Button>
  )
}

/** Orca's icon for it is only an outline, and an icon of our own cannot be given to a button. A button with a text has
 *  no other name than that, so the name is on the toolbar around it. */
function StopButton({ name, disabled, onPress }: { name: string; disabled: boolean; onPress: () => Promise<void> }) {
  const label = `Take down ${name}…`
  return (
    <Toolbar label={label}>
      <Button size="xs" variant="ghost" tooltip={label} disabled={disabled} onPress={onPress}>
        ■
      </Button>
    </Toolbar>
  )
}

/** Orca has no name and no tooltip for what is no control, so the state is in the name of the toolbar, too. */
function PodHeader({ pod, asked, expanded, onToggle }: { pod: Pod; asked: boolean; expanded: boolean; onToggle: () => void }) {
  const { name, worktree } = pod
  // Any other state says more than that a command did not finish.
  const word = pod.unfinished !== null && ['healthy', 'degraded'].includes(pod.state) ? 'unfinished' : pod.state
  const tone = word === 'unfinished' ? 'warning' : (POD_TONES[word] ?? 'neutral')
  const working = pod.state === 'busy' || pod.operation?.state === 'running'
  const canUp = pod.state === 'degraded' && pod.unfinished === null
  return (
    <Stack gap="none">
      <Row justify="between" gap="xs">
        <Row gap="xs">
          <Box shrink={false}>
            <Text size="xs" tone={tone}>
              ●
            </Text>
          </Box>
          <Text weight="semibold" truncate>
            {name}
          </Text>
          {/* What comes and goes with the state stands after the stop button, so that it stays where it is. By the keys Orca
              tells the controls apart: without them the focus of the keyboard goes from one to the next in the row. */}
          <Box direction="row" gap="xs" shrink={false}>
            {!asked && worktree !== null && pod.state !== 'unknown' && (
              <StopButton
                key="stop"
                name={name}
                disabled={working}
                onPress={attempt(pod.id, () => plugin.request('down.ask', { pod: pod.id }))}
              />
            )}
            {canUp && !asked && worktree !== null && (
              <IconButton
                key="up"
                icon="play"
                label={`Bring up ${name} again`}
                size="xs"
                disabled={working}
                onPress={attempt(pod.id, () => plugin.request('pod.up', { path: worktree }))}
              />
            )}
          </Box>
        </Row>
        <Box shrink={false}>
          <Toolbar label={`${name}: ${word}`}>
            <IconButton
              key="toggle"
              icon={expanded ? 'expand' : 'next'}
              label={`${expanded ? 'Collapse' : 'Expand'} ${name}`}
              size="xs"
              onPress={onToggle}
            />
          </Toolbar>
        </Box>
      </Row>
      {word !== 'healthy' && (
        <Text size="xs" tone={tone}>
          {word}
        </Text>
      )}
    </Stack>
  )
}

/** One line. A press opens the workspace, unless it is the open one or Orca has none. */
function Path({ pod, open }: { pod: Pod; open: boolean }) {
  const { worktree } = pod
  if (worktree === null || open || !pod.workspace) {
    return (
      <Text muted size="xs" truncate>
        {worktree === null ? 'The worktree of this pod is not known.' : shortPath(worktree)}
      </Text>
    )
  }
  return (
    // Only a button has a tooltip, and it does not cut its text: in a very narrow panel it scrolls.
    <Box direction="row" scroll="x">
      <Button
        size="xs"
        variant="ghost"
        tooltip={`Open ${worktree}`}
        onPress={attempt(pod.id, () => plugin.request('workspace.open', { pod: pod.id }))}
      >
        {shortPath(worktree)}
      </Button>
    </Box>
  )
}

function PodDetails({ pod, open }: { pod: Pod; open: boolean }) {
  const about = pod.hint ?? explain(pod)
  return (
    <Stack gap="sm">
      <Path pod={pod} open={open} />
      {pod.problems.map((problem, i) => (
        <Text key={i} tone="warning" size="xs">
          {problem}
        </Text>
      ))}
      {about !== null && <Text size="xs">{about}</Text>}
      {pod.services.length > 0 && (
        <Stack gap="xs">
          {pod.services.map((service) => (
            <ServiceRow key={service.name} pod={pod} service={service} />
          ))}
        </Stack>
      )}
      {pod.ports.length > 0 && (
        <Row gap="xs" wrap>
          {pod.ports.map((port) => (
            <PortButton key={port.name} pod={pod} port={port} />
          ))}
        </Row>
      )}
    </Stack>
  )
}

/** Collapsed, it still shows what is asked about the pod, what is being done to it and how that ended. */
function PodCard({ pod, now }: { pod: Pod; now: View }) {
  const { confirm, live } = now
  const open = isOpen(now, pod.id)
  const expanded = read(chosen)[pod.id] ?? open
  return (
    <Card>
      <Stack gap="sm">
        <PodHeader
          pod={pod}
          asked={confirm?.pod === pod.id}
          expanded={expanded}
          onToggle={() => choose(now, pod.id, !expanded)}
        />
        {expanded && <PodDetails pod={pod} open={open} />}
        {pod.operation && <OperationResult operation={pod.operation} place={pod.id} />}
        {confirm?.pod === pod.id && <ConfirmDown confirm={confirm} live={live.state === 'on'} />}
      </Stack>
    </Card>
  )
}

function CurrentWorkspace({ now }: { now: View }) {
  const { current } = now
  const { path, operation } = current
  if (current.pod) return <PodCard pod={current.pod} now={now} />
  if (current.state === 'looking') return <Spinner label={current.message} />
  return (
    <Stack gap="sm">
      {current.state === 'failed' || current.state === 'config_invalid' ? (
        <Callout
          tone="danger"
          title={current.state === 'failed' ? 'The state is not known' : 'The branchpod configuration is not valid'}
        >
          {current.message}
        </Callout>
      ) : (
        <EmptyState title={current.name ?? 'No workspace'} description={current.message} icon="layers">
          {current.state === 'no_pod' && path !== null && (
            <Button
              size="sm"
              icon="play"
              disabled={operation?.state === 'running'}
              onPress={attempt('current', () => plugin.request('pod.up', { path }))}
            >
              Bring up a pod
            </Button>
          )}
        </EmptyState>
      )}
      {operation && <OperationResult operation={operation} place="current" />}
    </Stack>
  )
}

function Live({ live }: { live: View['live'] }) {
  if (live.state === 'on' || live.state === 'starting') return null
  if (live.state === 'retrying') {
    return (
      <Callout tone="warning" title="Not live">
        Changes made elsewhere may be missing until the connection is back. {live.message}
      </Callout>
    )
  }
  return (
    <Callout tone="warning" title="Not live">
      {live.message} Until then, changes made elsewhere show only after a refresh.
    </Callout>
  )
}

export default function Panel() {
  const now = read(view)
  const problem = read(trouble)
  const count = now && `${now.usage.pods}${now.usage.max === null ? '' : ` / ${now.usage.max}`}`
  return (
    <Stack gap="md">
      <Row justify="between">
        <Row gap="xs">
          <Heading>Pods</Heading>
          {now?.tool.state === 'ready' && (
            <Badge tone={now.usage.full === null ? 'neutral' : 'warning'}>{count}</Badge>
          )}
        </Row>
        <IconButton
          icon="refresh"
          label="Refresh"
          size="sm"
          variant="ghost"
          onPress={attempt(null, () => show(plugin.request('view.refresh')))}
        />
      </Row>
      {problem !== null && (
        <Callout tone="danger" title="That did not work">
          {problem}
        </Callout>
      )}
      {now === null || now.tool.state === 'starting' ? (
        problem === null && <Spinner label="Looking for branchpod" />
      ) : now.tool.state !== 'ready' ? (
        <Callout tone="danger" title={TOOL_TITLES[now.tool.state]}>
          {now.tool.message}
        </Callout>
      ) : (
        <Stack gap="md">
          <Live live={now.live} />
          {now.usage.full !== null && <Callout tone="warning">{now.usage.full}</Callout>}
          {now.results.map((operation) => (
            <OperationResult key={operation.path} operation={operation} place="panel" />
          ))}
          <Heading level={2}>This workspace</Heading>
          {/* Orca drops the key of a card that has none around it or that stands in a list beside other elements. Then the
              focus of the keyboard goes to another pod when the cards move. */}
          <CurrentWorkspace key={now.current.pod?.id ?? 'none'} now={now} />
          {now.others.length > 0 && <Heading level={2}>Other pods</Heading>}
          {now.others.length > 0 && (
            <Stack gap="md">
              {now.others.map((pod) => (
                <PodCard key={pod.id} pod={pod} now={now} />
              ))}
            </Stack>
          )}
        </Stack>
      )}
    </Stack>
  )
}
