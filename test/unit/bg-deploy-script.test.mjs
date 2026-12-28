import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import pg from 'pg'

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..')

const BG_DEPLOY = path.join(ROOT, 'deploy/bluegreen/bg-deploy.sh')

test('bg-deploy.sh scans only pg-migrations, passes added migrations as a quoted array, and preserves guard stderr', () => {
  const script = fs.readFileSync(BG_DEPLOY, 'utf8')
  assert.match(script, /\/opt\/vm2api\/migrations/)
  assert.doesNotMatch(script, /\/opt\/vm2api\/src\/lib\/db\/migrations\b/)
  assert.match(script, /mapfile -t added_args <<<"\$added"/)
  assert.match(script, /--input-type=module - "\$\{added_args\[@\]\}"/)
  assert.doesNotMatch(script, /--input-type=module - \$added\b/)
  assert.doesNotMatch(script, /migration-guard\.mjs"\s+2>\/dev\/null/)
  assert.match(script, /migration guard stderr:/)
})

const STUB_DOCKER = `#!/usr/bin/env bash
S=$STUB_STATE
echo "docker $*" >>"$S/calls"
cmd=$1
shift
case $cmd in
inspect)
  [[ -e $S/running/\${!#} ]] || exit 1
  # The running file holds what identifies this run of the container.
  if [[ "$*" == *StartedAt* ]]; then cat "$S/running/\${!#}"; else echo true; fi
  ;;
compose)
  name=
  args=()
  while (($#)); do
    case $1 in
    -p) name=$2 && shift 2 ;;
    -f) shift 2 ;;
    *) args+=("$1") && shift ;;
    esac
  done
  case \${args[0]} in
  run)
    # The old-Node-settings check: 78 is kin-gateway's refusal.
    [[ "\${args[*]}" == *node-preflight* ]] && exit \${STUB_PREFLIGHT:-0}
    echo 001_init.sql
    ;;
  down) rm -f "$S/running/$name" ;;
  up)
    [[ $STUB_UP != fails ]] || exit 1
    touch "$S/running/$name"
    echo standby >"$S/role-$name"
    printf '%s\\n' '{"event":"vm2api-started"}' '{"event":"standby-warm"}' >>"$S/logs-$name"
    ;;
  esac
  ;;
exec)
  if [[ "$*" == *"exit helper refresh"* ]]; then echo yes; else echo 001_init.sql; fi
  ;;
logs) exec cat "$S/logs-\${!#}" 2>/dev/null ;; # exec: like the real CLI, a closed pipe kills this process
wait) ;;
stop) rm -f "$S/running/\${!#}" ;;
start) touch "$S/running/\${!#}" ;;
update)
  # The daemon refuses to switch the policy back on.
  [[ $STUB_UPDATE != fails || $1 != --restart=unless-stopped ]] || exit 1
  echo "\${1#--restart=}" >"$S/policy-$2"
  ;;
kill)
  sig=\${1#--signal=}
  name=$2
  [[ $sig != TERM || $STUB_TERM != exits ]] || rm -f "$S/running/$name"
  [[ $sig != HUP ]] || echo '{"msg":"[egress] exit helper refresh finished","report":{"ok":true}}' >>"$S/logs-$name"
  if [[ $sig == USR1 && $STUB_USR1 == jobs-stopped ]]; then
    # Started the handover, then stuck in the final flush: no handover-released within the window.
    echo '{"event":"handover-jobs-stopped"}' >>"$S/logs-$name"
    head -c 300000 /dev/zero | tr '\\0' '.' | fold -w 100 >>"$S/logs-$name"
  fi
  if [[ $sig == USR1 && $STUB_USR1 == released ]]; then
    # Hands over, but the new colour then never reports standby-activated.
    printf '%s\\n' '{"event":"handover-jobs-stopped"}' '{"event":"handover-released","ok":true}' >>"$S/logs-$name"
  fi
  ;;
esac
exit 0
`

const STUB_CURL = `#!/usr/bin/env bash
port=\${!#}
port=\${port##*:}
port=\${port%%/*}
if [[ $port == 8788 ]]; then name=vm2api-blue; else name=vm2api-green; fi
[[ -e $STUB_STATE/running/$name ]] || exit 7
r=$(cat "$STUB_STATE/role-$name" 2>/dev/null)
if [[ $r == leader ]]; then echo '{"status":"ok"}'; else echo "{\\"status\\":\\"ok\\",\\"role\\":\\"$r\\"}"; fi
`

function bgDeployStubs(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'bg-deploy-stub-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const bin = path.join(root, 'bin')
  const state = path.join(root, 'state')
  const project = path.join(root, 'project')
  for (const dir of [bin, path.join(state, 'running'), path.join(project, 'bluegreen')]) {
    fs.mkdirSync(dir, { recursive: true })
  }
  fs.writeFileSync(path.join(bin, 'docker'), STUB_DOCKER, { mode: 0o755 })
  fs.writeFileSync(path.join(bin, 'curl'), STUB_CURL, { mode: 0o755 })
  // wait_log polls with `sleep 0.5`; the stub makes every wait instant.
  fs.writeFileSync(path.join(bin, 'sleep'), '#!/bin/sh\nexit 0\n', { mode: 0o755 })
  // Script defaults only (ports 8788/8789, names vm2api-blue/green): drop any BG_* from the caller.
  const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => !key.startsWith('BG_')))
  Object.assign(env, {
    PATH: `${bin}:${process.env.PATH}`,
    STUB_STATE: state,
    BG_PROJECT_DIR: project,
    BG_STATE_DIR: path.join(project, 'bluegreen'),
  })
  return { root, bin, state, project, env }
}

test('bg-deploy.sh wait_log finds a match followed by more than a pipe buffer of log output', (t) => {
  const { root, env } = bgDeployStubs(t)
  const script = fs.readFileSync(BG_DEPLOY, 'utf8')
  // Only the log helpers: the script itself runs a deploy at top level.
  const fns = [...script.matchAll(/^(?:log_has|wait_log)\(\) \{[\s\S]*?^\}$/gm)].map((m) => m[0])
  assert.ok(
    fns.some((f) => f.startsWith('wait_log()')),
    'wait_log must exist in bg-deploy.sh',
  )
  const logFile = path.join(root, 'state', 'logs-vm2api-green')
  fs.writeFileSync(logFile, `{"event":"vm2api-started"}\n${'.'.repeat(99).concat('\n').repeat(3000)}`)
  const run = (regex) =>
    spawnSync(
      'bash',
      [
        '-c',
        `set -euo pipefail\n${fns.join('\n')}\nwait_log vm2api-green 2026-01-01T00:00:00 '${regex}' 2 && echo found || echo missing`,
      ],
      { env, encoding: 'utf8' },
    )
  const hit = run('"event":"vm2api-started"')
  assert.equal(hit.status, 0, hit.stderr)
  assert.equal(hit.stdout.trim(), 'found', 'grep -q exiting early must not turn into SIGPIPE 141 = not found')
  const miss = run('"event":"standby-warm"')
  assert.equal(miss.stdout.trim(), 'missing', miss.stderr)
})

test('bg-deploy.sh waits for a handover event the gateway really emits', () => {
  // A flush that outlasts the wait must still be seen as a started handover, so the old leader is restarted.
  const script = fs.readFileSync(BG_DEPLOY, 'utf8')
  assert.match(script, /log_has "\$\(cname "\$old"\)" "\$since" '"event":"handover-\(jobs-stopped\|released\)"'/)
  const events = fs.readFileSync(
    path.join(path.dirname(BG_DEPLOY), '../../crates/gateway/gateway-bin/src/events.rs'),
    'utf8',
  )
  for (const name of ['handover-jobs-stopped', 'handover-released']) assert.ok(events.includes(`"${name}"`), name)
})

test('bg-deploy.sh keeps the running colour when the target refuses the old Node settings', (t) => {
  for (const args of [[], ['--restart']]) {
    const { state, project, env } = bgDeployStubs(t)
    fs.writeFileSync(path.join(project, 'bluegreen', 'active'), 'blue\n')
    fs.writeFileSync(path.join(state, 'running', 'vm2api-blue'), '')
    fs.writeFileSync(path.join(state, 'role-vm2api-blue'), 'leader\n')
    const res = spawnSync('bash', [BG_DEPLOY, ...args], {
      env: { ...env, STUB_PREFLIGHT: '78' },
      encoding: 'utf8',
      timeout: 60_000,
    })
    const calls = fs.readFileSync(path.join(state, 'calls'), 'utf8')
    assert.equal(res.status, 78, `${args}: ${res.stderr}`)
    assert.match(calls, /node-preflight/)
    assert.doesNotMatch(calls, /^docker (stop|kill|rm)\b| up -d | down /m, `${args}`)
    assert.equal(fs.existsSync(path.join(state, 'running', 'vm2api-blue')), true)
  }
})

test('bg-deploy.sh leaves the old leader alone when it did not react to SIGUSR1', (t) => {
  const { state, project, env } = bgDeployStubs(t)
  fs.writeFileSync(path.join(project, 'bluegreen', 'active'), 'blue\n')
  fs.writeFileSync(path.join(state, 'running', 'vm2api-blue'), '')
  fs.writeFileSync(path.join(state, 'role-vm2api-blue'), 'leader\n')
  const res = spawnSync('bash', [BG_DEPLOY], {
    env: { ...env, STUB_USR1: 'ignored' },
    encoding: 'utf8',
    timeout: 60_000,
  })
  const calls = fs.readFileSync(path.join(state, 'calls'), 'utf8')
  const log = fs.readFileSync(path.join(project, 'bluegreen', 'deploy.log'), 'utf8')
  assert.equal(res.status, 1, res.stderr)
  assert.match(calls, /^docker compose -p vm2api-green .* down --timeout 5$/m)
  // Never started handing over: it is still a full leader, so only the standby goes.
  assert.doesNotMatch(calls, /^docker (restart|stop|update)|--signal=(TERM|USR2)/m, log)
  assert.match(log, /FAILED: blue did not react to SIGUSR1; removing green, blue keeps serving/)
})

test('bg-deploy.sh lets the old leader settle its requests before it is started again', (t) => {
  for (const [usr1, message, update, term] of [
    // Its jobs are stopped and it releases the lock once the flush returns: only a restart brings a leader back.
    ['jobs-stopped', /FAILED: blue did not release the lock cleanly; removing green and restarting blue as leader/],
    ['released', /FAILED: green did not activate; restarting blue as leader/],
    ['released', /FAILED: could not restore the restart policy of vm2api-blue/, 'fails'],
    ['released', /FAILED: green did not activate/, '', 'exits'],
  ]) {
    const { state, project, env } = bgDeployStubs(t)
    const label = `usr1=${usr1} update=${update} term=${term}`
    fs.writeFileSync(path.join(project, 'bluegreen', 'active'), 'blue\n')
    fs.writeFileSync(path.join(project, 'bluegreen', 'draining'), 'id-0 earlier\n')
    fs.writeFileSync(path.join(state, 'running', 'vm2api-blue'), '')
    fs.writeFileSync(path.join(state, 'role-vm2api-blue'), 'leader\n')
    fs.mkdirSync(path.join(project, 'data', 'run'), { recursive: true })
    const res = spawnSync('bash', [BG_DEPLOY], {
      env: { ...env, STUB_USR1: usr1, STUB_UPDATE: update ?? '', STUB_TERM: term ?? '' },
      encoding: 'utf8',
      timeout: 60_000,
    })
    const calls = fs.readFileSync(path.join(state, 'calls'), 'utf8')
    const log = fs.readFileSync(path.join(project, 'bluegreen', 'deploy.log'), 'utf8')
    assert.equal(res.status, 1, `${label}: ${res.stderr}`)
    assert.match(log, /FAILED/, label)
    assert.match(calls, /^docker compose -p vm2api-green .* down --timeout 5$/m, `${label}: new colour removed`)
    assert.equal(fs.existsSync(path.join(state, 'running', 'vm2api-green')), false, label)
    assert.equal(/--signal=USR2/.test(calls), usr1 === 'released', label)
    const old = calls
      .split('\n')
      .filter((line) => /^docker (update|kill|stop|start|restart) .*vm2api-blue$/.test(line) && !line.includes('USR1'))
    assert.deepEqual(
      old,
      [
        'docker update --restart=no vm2api-blue',
        'docker kill --signal=TERM vm2api-blue',
        ...(term === 'exits' ? [] : ['docker stop -t 20 vm2api-blue']),
        'docker update --restart=unless-stopped vm2api-blue',
        'docker start vm2api-blue',
      ],
      label,
    )
    assert.match(log, message, label)
    assert.equal(fs.existsSync(path.join(state, 'running', 'vm2api-blue')), true, `${label}: old colour runs`)
    if (update !== 'fails') {
      assert.equal(fs.readFileSync(path.join(state, 'policy-vm2api-blue'), 'utf8'), 'unless-stopped\n', label)
    }
    assert.equal(fs.readFileSync(path.join(project, 'bluegreen', 'active'), 'utf8'), 'blue\n', label)
    // Only a cutover writes this marker.
    assert.equal(fs.readFileSync(path.join(project, 'bluegreen', 'draining'), 'utf8'), 'id-0 earlier\n', label)
  }
})

test('bg-deploy.sh --restart signals once, waits, and leaves time to settle after the second signal', (t) => {
  for (const [grace, term, waits, stop, warns] of [
    [undefined, 'ignored', 80, 20, false], // 100s in all, as before
    ['30', 'ignored', 10, 20, false],
    ['12', 'ignored', 0, 12, false], // too short to wait: settle at once
    ['11', 'ignored', 0, 11, true], // too short to settle
    [undefined, 'exits', 0, null, false],
  ]) {
    const { state, project, env } = bgDeployStubs(t)
    fs.writeFileSync(path.join(project, 'bluegreen', 'active'), 'blue\n')
    fs.writeFileSync(path.join(state, 'running', 'vm2api-blue'), '')
    // Count the waits between the first signal and the next command that ends the container.
    fs.writeFileSync(path.join(env.PATH.split(':')[0], 'sleep'), '#!/bin/sh\necho "sleep $1" >>"$STUB_STATE/calls"\n', {
      mode: 0o755,
    })
    const res = spawnSync('bash', [BG_DEPLOY, '--restart'], {
      env: { ...env, STUB_TERM: term, ...(grace && { BG_RESTART_GRACE: grace }) },
      encoding: 'utf8',
      timeout: 60_000,
    })
    const label = `grace=${grace} term=${term}`
    assert.equal(res.status, 0, `${label}: ${res.stderr}`)
    const calls = fs.readFileSync(path.join(state, 'calls'), 'utf8').split('\n')
    const at = (re) => calls.findIndex((line) => re.test(line))
    const policy = at(/^docker update --restart=no vm2api-blue$/)
    const first = at(/^docker kill --signal=TERM vm2api-blue$/)
    const second = at(/^docker stop /)
    const up = at(/ up -d .*--force-recreate/)
    assert.ok(policy >= 0 && policy < first && first < up, `${label}: ${calls.join('\n')}`)
    assert.equal(calls.slice(first, up).filter((line) => line === 'sleep 1').length, waits, label)
    if (stop === null) assert.equal(second, -1, label)
    else {
      assert.equal(calls[second], `docker stop -t ${stop} vm2api-blue`, label)
      assert.ok(first < second && second < up, label)
    }
    const log = fs.readFileSync(path.join(project, 'bluegreen', 'deploy.log'), 'utf8')
    assert.equal(/WARNING: BG_RESTART_GRACE=11 is below 12s/.test(log), warns, label)
  }
})

test('bg-deploy.sh --restart brings the old container back when the new one cannot be created', (t) => {
  const { state, project, env } = bgDeployStubs(t)
  fs.writeFileSync(path.join(project, 'bluegreen', 'active'), 'blue\n')
  fs.writeFileSync(path.join(state, 'running', 'vm2api-blue'), '')
  const res = spawnSync('bash', [BG_DEPLOY, '--restart'], {
    env: { ...env, STUB_UP: 'fails' },
    encoding: 'utf8',
    timeout: 60_000,
  })
  assert.equal(res.status, 1, res.stderr)
  const calls = fs.readFileSync(path.join(state, 'calls'), 'utf8')
  // The restart policy was switched off for the stop, so it has to come back as well.
  assert.match(
    calls,
    / up -d .*\n(.*\n)*docker update --restart=unless-stopped vm2api-blue\ndocker start vm2api-blue\n/,
  )
  assert.equal(fs.existsSync(path.join(state, 'running', 'vm2api-blue')), true)
  assert.match(
    fs.readFileSync(path.join(project, 'bluegreen', 'deploy.log'), 'utf8'),
    /FAILED: could not recreate blue; started vm2api-blue again/,
  )
})

test('bg-deploy.sh --cutover tells a draining colour to stop only once', (t) => {
  const { bin, state, project, env } = bgDeployStubs(t)
  fs.writeFileSync(path.join(project, 'bluegreen', 'active'), 'blue\n')
  fs.writeFileSync(path.join(state, 'running', 'vm2api-green'), '')
  fs.writeFileSync(path.join(state, 'role-vm2api-green'), 'leader\n')
  // It gave up its leadership before the first attempt, so its role is the same in every step.
  const old = path.join(state, 'running', 'vm2api-blue')
  fs.writeFileSync(old, 'id-1 first\n')
  fs.writeFileSync(path.join(state, 'role-vm2api-blue'), 'draining\n')
  fs.writeFileSync(path.join(bin, 'socat'), '#!/bin/sh\nexit $STUB_SOCAT\n', { mode: 0o755 })
  // No drain watcher in the background.
  fs.writeFileSync(path.join(bin, 'nohup'), '#!/bin/sh\nexit 0\n', { mode: 0o755 })
  env.BG_HAPROXY_STATE = path.join(state, 'server-state')
  fs.writeFileSync(path.join(state, 'calls'), '')
  const cutover = (socat, status) => {
    const res = spawnSync('bash', [BG_DEPLOY, '--cutover', 'blue', 'green'], {
      env: { ...env, STUB_SOCAT: socat },
      encoding: 'utf8',
      timeout: 60_000,
    })
    assert.equal(res.status, status, res.stderr)
    const calls = fs.readFileSync(path.join(state, 'calls'), 'utf8')
    return calls.match(/^docker kill --signal=TERM vm2api-blue$/gm)?.length ?? 0
  }
  assert.equal(cutover('1', 3), 0, 'haproxy still sends it traffic')
  assert.equal(cutover('0', 0), 1, 'continued after haproxy was fixed')
  assert.equal(cutover('0', 0), 1, 'a second signal would cut off its requests')
  fs.writeFileSync(old, 'id-1 second\n')
  assert.equal(cutover('0', 0), 2, 'the container was started again since')
})

test('bg-deploy.sh records the new colour switching the Go exit helpers', (t) => {
  const { state, project, env } = bgDeployStubs(t)
  fs.writeFileSync(path.join(project, 'bluegreen', 'active'), 'green\n')
  fs.writeFileSync(path.join(state, 'running', 'vm2api-green'), '')
  // --finish also talks to the haproxy admin socket.
  fs.writeFileSync(path.join(env.PATH.split(':')[0], 'socat'), '#!/bin/sh\nexit 0\n', { mode: 0o755 })
  env.BG_HAPROXY_STATE = path.join(state, 'server-state')
  const res = spawnSync('bash', [BG_DEPLOY, '--finish', 'blue', 'green'], { env, encoding: 'utf8', timeout: 60_000 })
  assert.equal(res.status, 0, res.stderr)
  assert.match(
    fs.readFileSync(path.join(project, 'bluegreen', 'deploy.log'), 'utf8'),
    /exit helper refresh finished.*"ok":true/,
  )
})
