import assert from 'node:assert/strict'
import { spawn, spawnSync } from 'node:child_process'
import { once } from 'node:events'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { setTimeout as delay } from 'node:timers/promises'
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

// `ctrl-c LINE`: at the first LINE which matches STUB_INTERRUPT, signals the script's process group as a terminal
// does, and succeeds when the caller is in that group.
const STUB_CTRL_C = `#!/usr/bin/env bash
[[ $1 == *$STUB_INTERRUPT* && ! -e $STUB_STATE/interrupted ]] || exit 1
echo "$1" >"$STUB_STATE/interrupted"
group=$(<"$STUB_STATE/group")
caller=$(ps -o pgid= -p $PPID)
kill -s "$STUB_SIGNAL" -- "-$group"
((caller == group))
`

const STUB_DOCKER = `#!/usr/bin/env bash
S=$STUB_STATE
line="docker $*"
echo "$line" >>"$S/calls"
# The real CLI handles Ctrl-C itself, so it stops even where the script ignores the signal.
interrupted() { [[ -z $STUB_INTERRUPT ]] || ! ctrl-c "$line" || exit 130; }
[[ "$1 $*" == kill* || "$*" == *" up -d "* ]] || interrupted
# Stays in the first command which matches STUB_HOLD until the test writes "go".
if [[ -n $STUB_HOLD && $line == *$STUB_HOLD* ]] && mkdir "$S/held" 2>/dev/null; then
  for ((i = 0; i < 1200; i++)); do
    [[ -d $S/held && ! -e $S/go ]] || break
    /bin/sleep 0.05
  done
fi
[[ -z $STUB_FAIL || $line != "docker $STUB_FAIL"* ]] || exit 1
cmd=$1
shift
# running/NAME and stopped/NAME hold "ID STARTED_AT" of the latest run. exiting/NAME: told to stop and
# still up for that many more looks at it; restarting/NAME: the daemon starts it again after that.
ended() { [[ ! -e $S/running/$1 ]] || mv "$S/running/$1" "$S/stopped/$1"; }
started() {
  echo run >>"$S/runs"
  echo "id-0 run-$(grep -c . "$S/runs")" >"$S/running/$1"
  rm -f "$S/stopped/$1" "$S/exiting/$1"
  echo leader >"$S/role-$1"
}
case $cmd in
inspect)
  name=\${!#}
  # unreadable: that many looks fail. The text is what Docker 29 says while its daemon is away.
  if [[ -e $S/unreadable ]]; then
    left=$(<"$S/unreadable")
    if ((left > 1)); then echo $((left - 1)) >"$S/unreadable"; else rm "$S/unreadable"; fi
    echo "failed to connect to the docker API at unix:///var/run/docker.sock: dial unix /var/run/docker.sock: connect: no such file or directory" >&2
    exit 1
  fi
  [[ $STUB_STARTED_AT != fails || $2 != '{{.State.StartedAt}}' ]] || exit 1
  if [[ -e $S/exiting/$name ]]; then
    left=$(<"$S/exiting/$name")
    if ((left > 0)); then
      echo $((left - 1)) >"$S/exiting/$name"
    else
      rm "$S/exiting/$name"
      ended "$name"
      [[ ! -e $S/restarting ]] || { rm "$S/restarting" && started "$name"; }
    fi
  fi
  up=false
  [[ ! -e $S/running/$name ]] || up=true
  run=$(cat "$S/running/$name" "$S/stopped/$name" 2>/dev/null)
  [[ $up == true || -e $S/stopped/$name ]] || exit 1
  out=\${2//'{{.State.Running}}'/$up}
  out=\${out//'{{.Id}}'/\${run% *}}
  echo "\${out//'{{.State.StartedAt}}'/\${run#* }}"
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
    # From here on nothing can be written to that file: a directory stops root as well.
    [[ -z $STUB_BLOCK ]] || { rm "$STUB_BLOCK" && mkdir "$STUB_BLOCK"; }
    [[ $STUB_UP != fails ]] || exit 1
    # Between removing the old container and starting the new one.
    rm -f "$S/running/$name" "$S/stopped/$name"
    interrupted
    # The real CLI ends when it cannot write its progress, even where the script ignores SIGPIPE.
    echo "Container $name Started" >&2 || exit 141
    started "$name"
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
stop | restart)
  name=\${!#}
  if [[ -n $STUB_END && -e $S/running/$name ]]; then
    # The command is over, the container is not: Ctrl-C ends only the CLI, and the daemon goes on;
    # or the daemon gave up waiting for the exit, and then it does not start the container either.
    echo 3 >"$S/exiting/$name"
    [[ $STUB_END != away ]] || echo 4 >"$S/unreadable"
    [[ $STUB_END == early ]] || exit 1
    [[ $cmd != restart ]] || touch "$S/restarting"
    exit 130
  fi
  ended "$name"
  [[ $cmd == stop ]] && exit 0
  [[ $STUB_START != fails ]] || exit 1
  started "$name"
  ;;
start)
  # Like the daemon: nothing to do, and no error, while the container still runs.
  [[ ! -e $S/running/\${!#} ]] || exit 0
  [[ $STUB_START != fails ]] || exit 1
  # The entrypoint of a single container refuses to run next to a blue/green marker.
  [[ \${!#} != vm2api || ! -e data/run/bg-active-blue ]] || exit 0
  started "\${!#}"
  ;;
rm) rm -f "$S/running/\${!#}" "$S/stopped/\${!#}" ;;
update)
  # The daemon refuses to switch the policy back on.
  [[ $STUB_UPDATE != fails || $1 != --restart=unless-stopped ]] || exit 1
  echo "\${1#--restart=}" >"$S/policy-$2"
  ;;
kill)
  sig=\${1#--signal=}
  name=$2
  # Exits some time after the script is over, unless something ends it sooner.
  [[ $sig != TERM ]] || echo 1000 >"$S/exiting/$name"
  [[ $sig != TERM || $STUB_TERM != exits ]] || { ended "$name" && rm "$S/exiting/$name"; }
  if [[ $sig == TERM && $STUB_TERM == unreadable ]]; then
    # Exits soon, and Ctrl-C hits the next look at it.
    echo 3 >"$S/exiting/$name"
    echo 1 >"$S/unreadable"
  fi
  [[ $sig != HUP ]] || echo '{"msg":"[egress] exit helper refresh finished","report":{"ok":true}}' >>"$S/logs-$name"
  if [[ $sig == USR1 && $STUB_USR1 == jobs-stopped ]]; then
    # Started the handover, then stuck in the final flush: no handover-released within the window.
    echo '{"event":"handover-jobs-stopped"}' >>"$S/logs-$name"
    head -c 300000 /dev/zero | tr '\\0' '.' | fold -w 100 >>"$S/logs-$name"
  fi
  if [[ $sig == USR1 && $STUB_USR1 == released ]]; then
    # Hands over, but the new colour then never reports standby-activated without STUB_USR2=activated.
    printf '%s\\n' '{"event":"handover-jobs-stopped"}' '{"event":"handover-released","ok":true}' >>"$S/logs-$name"
    echo draining >"$S/role-$name"
  fi
  if [[ $sig == USR2 && $STUB_USR2 == activated ]]; then
    echo '{"event":"standby-activated"}' >>"$S/logs-$name"
    echo leader >"$S/role-$name"
  fi
  interrupted
  ;;
esac
exit 0
`

const STUB_CURL = `#!/usr/bin/env bash
port=\${!#}
port=\${port##*:}
port=\${port%%/*}
if [[ $port == 8788 ]]; then name=vm2api-blue; else name=vm2api-green; fi
[[ -e $STUB_STATE/running/$name && $STUB_HEALTH != fails ]] || exit 7
r=$(cat "$STUB_STATE/role-$name" 2>/dev/null)
if [[ $r == leader ]]; then echo '{"status":"ok"}'; else echo "{\\"status\\":\\"ok\\",\\"role\\":\\"$r\\"}"; fi
`

function bgDeployStubs(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'bg-deploy-stub-'))
  const bin = path.join(root, 'bin')
  const state = path.join(root, 'state')
  // A script which is still held has to end first: without the directory it would go on without the stubs.
  const held = []
  t.after(async () => {
    fs.writeFileSync(path.join(state, 'go'), '')
    await Promise.all(held)
    fs.rmSync(root, { recursive: true, force: true })
  })
  const project = path.join(root, 'project')
  const containers = ['running', 'stopped', 'exiting'].map((dir) => path.join(state, dir))
  for (const dir of [bin, ...containers, path.join(project, 'bluegreen')]) {
    fs.mkdirSync(dir, { recursive: true })
  }
  fs.writeFileSync(path.join(bin, 'docker'), STUB_DOCKER, { mode: 0o755 })
  fs.writeFileSync(path.join(bin, 'curl'), STUB_CURL, { mode: 0o755 })
  fs.writeFileSync(path.join(bin, 'ctrl-c'), STUB_CTRL_C, { mode: 0o755 })
  // wait_log polls with `sleep 0.5`; the stub makes every wait instant.
  const sleep = '#!/bin/sh\n[ -z "$STUB_INTERRUPT" ] || ctrl-c "sleep $*"\nexit 0\n'
  fs.writeFileSync(path.join(bin, 'sleep'), sleep, { mode: 0o755 })
  // Script defaults only (ports 8788/8789, names vm2api-blue/green): drop any BG_* from the caller.
  const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => !key.startsWith('BG_')))
  Object.assign(env, {
    PATH: `${bin}:${process.env.PATH}`,
    STUB_STATE: state,
    // Whatever gets past the stub must not reach a real daemon.
    DOCKER_HOST: 'unix:///nonexistent/docker.sock',
    BG_PROJECT_DIR: project,
    BG_STATE_DIR: path.join(project, 'bluegreen'),
  })
  return { root, bin, state, project, env, held }
}

/** What a container is once everything the script left behind has happened: its run, or null when it is down. */
function finalRun(state, name) {
  if (fs.existsSync(path.join(state, 'exiting', name)) && !fs.existsSync(path.join(state, 'restarting'))) return null
  const file = path.join(state, 'running', name)
  return fs.existsSync(file) ? fs.readFileSync(file, 'utf8').trim() : null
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
  for (const [usr1, message, update, term, fail] of [
    // Its jobs are stopped and it releases the lock once the flush returns: only a restart brings a leader back.
    ['jobs-stopped', /FAILED: blue did not release the lock cleanly; removing green and restarting blue as leader/],
    ['released', /FAILED: green did not activate; restarting blue as leader/],
    ['released', /FAILED: could not restore the restart policy of vm2api-blue/, 'fails'],
    ['released', /FAILED: green did not activate/, '', 'exits'],
    ['released', /FAILED: green did not activate; restarting blue as leader/, '', '', 'kill --signal=USR2'],
  ]) {
    const { state, project, env } = bgDeployStubs(t)
    const label = `usr1=${usr1} update=${update} term=${term} fail=${fail}`
    fs.writeFileSync(path.join(project, 'bluegreen', 'active'), 'blue\n')
    fs.writeFileSync(path.join(project, 'bluegreen', 'draining'), 'id-0 earlier\n')
    fs.writeFileSync(path.join(state, 'running', 'vm2api-blue'), 'id-0 first\n')
    fs.writeFileSync(path.join(state, 'role-vm2api-blue'), 'leader\n')
    fs.mkdirSync(path.join(project, 'data', 'run'), { recursive: true })
    const res = spawnSync('bash', [BG_DEPLOY], {
      env: { ...env, STUB_USR1: usr1, STUB_UPDATE: update ?? '', STUB_TERM: term ?? '', STUB_FAIL: fail ?? '' },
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
        // One command for the daemon to stop and start it, so nothing is left to do if the script is cut off.
        term === 'exits' ? 'docker start vm2api-blue' : 'docker restart -t 20 vm2api-blue',
        ...Array(update === 'fails' ? 2 : 1).fill('docker update --restart=unless-stopped vm2api-blue'),
      ],
      label,
    )
    assert.match(log, message, label)
    assert.match(finalRun(state, 'vm2api-blue') ?? 'down', /^id-0 run-/, `${label}: old colour runs again`)
    if (update !== 'fails') {
      assert.equal(fs.readFileSync(path.join(state, 'policy-vm2api-blue'), 'utf8'), 'unless-stopped\n', label)
    }
    assert.equal(fs.readFileSync(path.join(project, 'bluegreen', 'active'), 'utf8'), 'blue\n', label)
    // Only a cutover writes this marker.
    assert.equal(fs.readFileSync(path.join(project, 'bluegreen', 'draining'), 'utf8'), 'id-0 earlier\n', label)
  }
})

test('bg-deploy.sh does not take a container which is still exiting for one it started again', async (t) => {
  for (const [args, stubs, down] of [
    [[], { STUB_END: 'early' }], // Ctrl-C during the last wait
    [[], { STUB_END: 'fails' }],
    [[], { STUB_TERM: 'unreadable' }], // Ctrl-C during a look at the container
    [[], { STUB_END: 'away' }], // the daemon itself restarts, which is not a missing container
    [[], { STUB_TERM: 'exits', STUB_STARTED_AT: 'fails' }], // its first run is unknown
    [[], { STUB_END: 'fails', STUB_START: 'fails' }, /FAILED: vm2api-blue does not start; the service is down/],
    [['--restart'], { STUB_UP: 'fails', STUB_END: 'early' }],
    [['--restart'], { STUB_UP: 'fails', STUB_END: 'fails' }],
    [
      ['--restart'],
      { STUB_UP: 'fails', STUB_END: 'fails', STUB_START: 'fails' },
      /FAILED: could not recreate blue and vm2api-blue does not start; the service is down/,
    ],
  ]) {
    await t.test(JSON.stringify([args, stubs]), (t) => {
      const { state, project, env } = bgDeployStubs(t)
      fs.writeFileSync(path.join(project, 'bluegreen', 'active'), 'blue\n')
      fs.writeFileSync(path.join(state, 'running', 'vm2api-blue'), 'id-0 first\n')
      fs.writeFileSync(path.join(state, 'role-vm2api-blue'), 'leader\n')
      fs.mkdirSync(path.join(project, 'data', 'run'), { recursive: true })
      const res = spawnSync('bash', [BG_DEPLOY, ...args], {
        env: { ...env, STUB_USR1: 'released', ...stubs },
        encoding: 'utf8',
        timeout: 60_000,
      })
      const log = fs.readFileSync(path.join(project, 'bluegreen', 'deploy.log'), 'utf8')
      assert.equal(res.status, 1, res.stderr)
      if (down) {
        assert.equal(finalRun(state, 'vm2api-blue'), null)
        assert.match(log, down)
      } else {
        // The new colour was the first run, unless it could not be created.
        const run = args.length ? 'id-0 run-1' : 'id-0 run-2'
        assert.equal(finalRun(state, 'vm2api-blue') ?? 'down', run, `started again, and only once\n${log}`)
        assert.doesNotMatch(log, /the service is down/)
      }
      assert.equal(fs.readFileSync(path.join(state, 'policy-vm2api-blue'), 'utf8'), 'unless-stopped\n')
    })
  }
})

test('bg-deploy.sh --restart signals once, waits, and leaves time to settle after the second signal', (t) => {
  for (const [grace, term, waits, stop, warns] of [
    [undefined, 'ignored', 80, 20], // 100s in all, as before
    ['30', 'ignored', 10, 20],
    ['12', 'ignored', 0, 12], // too short to wait: settle at once
    ['11', 'ignored', 0, 11, 'BG_RESTART_GRACE=11 is below 12s'], // too short to settle
    // A rollback has already stopped the service when it gets here, so a typo must not end the script.
    ['100s', 'ignored', 80, 20, 'BG_RESTART_GRACE=100s is not a number of seconds; using 100'],
    [undefined, 'exits', 0, null],
  ]) {
    const { state, project, env } = bgDeployStubs(t)
    fs.writeFileSync(path.join(project, 'bluegreen', 'active'), 'blue\n')
    fs.writeFileSync(path.join(state, 'running', 'vm2api-blue'), 'id-0 first\n')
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
    assert.deepEqual(log.match(/(?<=WARNING: )BG_RESTART_GRACE=.*?(?=; unfinished|$)/gm), warns ? [warns] : null, label)
  }
})

test('bg-deploy.sh --status works with a bad BG_RESTART_GRACE and writes nothing to the log', (t) => {
  const { bin, project, env } = bgDeployStubs(t)
  fs.writeFileSync(path.join(project, 'bluegreen', 'active'), 'blue\n')
  fs.writeFileSync(path.join(bin, 'socat'), '#!/bin/sh\nexit 0\n', { mode: 0o755 })
  const res = spawnSync('bash', [BG_DEPLOY, '--status'], {
    env: { ...env, BG_RESTART_GRACE: '100s' },
    encoding: 'utf8',
    timeout: 60_000,
  })
  assert.equal(res.status, 0, res.stderr)
  assert.match(res.stdout, /^active=blue /)
  assert.match(res.stderr, /BG_RESTART_GRACE=100s is not a number of seconds/)
  assert.equal(fs.existsSync(path.join(project, 'bluegreen', 'deploy.log')), false)
})

test('bg-deploy.sh --status does not hit SIGPIPE when socat exits without reading stdin and preserves socat exit status', (t) => {
  const { bin, project, env } = bgDeployStubs(t)
  fs.writeFileSync(path.join(project, 'bluegreen', 'active'), 'blue\n')
  // Exceed the OS pipe buffer (64 KiB on Linux/macOS) while staying under Linux MAX_ARG_STRLEN (128 KiB):
  // `echo "$1" | socat` blocks and deterministically dies with SIGPIPE (141) when socat exits unread.
  const largeBackend = 'a'.repeat(80_000)

  fs.writeFileSync(path.join(bin, 'socat'), '#!/bin/sh\nexit 0\n', { mode: 0o755 })
  const unreadOk = spawnSync('bash', [BG_DEPLOY, '--status'], {
    env: { ...env, BG_HAPROXY_BACKEND: largeBackend },
    encoding: 'utf8',
    timeout: 60_000,
  })
  assert.equal(unreadOk.status, 0, unreadOk.stderr)
  assert.match(unreadOk.stdout, /^active=blue /)

  fs.writeFileSync(path.join(bin, 'socat'), '#!/bin/sh\nexit 1\n', { mode: 0o755 })
  const unreadFail = spawnSync('bash', [BG_DEPLOY, '--status'], {
    env: { ...env, BG_HAPROXY_BACKEND: largeBackend },
    encoding: 'utf8',
    timeout: 60_000,
  })
  assert.equal(unreadFail.status, 1, unreadFail.stderr)

  fs.writeFileSync(
    path.join(bin, 'socat'),
    '#!/usr/bin/env bash\nread -r cmd\n[[ $cmd == "show servers state app" ]] || exit 2\nprintf "1\\n# header\\n3 app 1 blue 127.0.0.1 2 0\\n"\n',
    { mode: 0o755 },
  )
  const withState = spawnSync('bash', [BG_DEPLOY, '--status'], {
    env,
    encoding: 'utf8',
    timeout: 60_000,
  })
  assert.equal(withState.status, 0, withState.stderr)
  assert.match(withState.stdout, /^haproxy blue admin_state=0 op_state=2$/m)
})

test('bg-deploy.sh --restart brings the old container back when the new one cannot be created', (t) => {
  const { state, project, env } = bgDeployStubs(t)
  fs.writeFileSync(path.join(project, 'bluegreen', 'active'), 'blue\n')
  fs.writeFileSync(path.join(state, 'running', 'vm2api-blue'), 'id-0 first\n')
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
    / up -d .*\n(.*\n)*docker start vm2api-blue\n(.*\n)*docker update --restart=unless-stopped vm2api-blue\n/,
  )
  assert.match(finalRun(state, 'vm2api-blue') ?? 'down', /^id-0 run-/)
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
  const cutover = (socat, status, fail = '') => {
    const res = spawnSync('bash', [BG_DEPLOY, '--cutover', 'blue', 'green'], {
      env: { ...env, STUB_SOCAT: socat, STUB_FAIL: fail },
      encoding: 'utf8',
      timeout: 60_000,
    })
    assert.equal(res.status, status, res.stderr)
    const calls = fs.readFileSync(path.join(state, 'calls'), 'utf8')
    return calls.match(/^docker kill --signal=TERM vm2api-blue$/gm)?.length ?? 0
  }
  assert.equal(cutover('1', 3), 0, 'haproxy still sends it traffic')
  for (const [fail, terms] of [
    ['update --restart=no', 0], // without this the container would come back after it exits
    ['kill --signal=TERM', 1],
  ]) {
    assert.equal(cutover('0', 3, fail), terms, fail)
    const log = fs.readFileSync(path.join(project, 'bluegreen', 'deploy.log'), 'utf8').trim()
    assert.match(log.split('\n').at(-1), /FAILED: traffic is on green, but blue .* --cutover blue green$/, fail)
  }
  assert.equal(cutover('0', 0), 2, 'continued after haproxy was fixed')
  assert.equal(cutover('0', 0), 2, 'a second signal would cut off its requests')
  fs.writeFileSync(old, 'id-1 second\n')
  assert.equal(cutover('0', 0), 3, 'the container was started again since')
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

/**
 * Run the script as the foreground job of a terminal, its output piped into `cat`. Ctrl-C and a lost SSH
 * connection signal the whole job, so `cat` goes first and nobody reads the output any more. It is started by a
 * relative path, which means nothing after its own `cd`.
 */
function runInterrupted(env, args, interrupt, signal) {
  const job = 'set -m; { echo "$BASHPID" >"$STUB_STATE/group"; exec bash "$@" 2>&1; } | cat & wait'
  const res = spawnSync('bash', ['-c', job, 'job', './bg-deploy.sh', ...args], {
    cwd: path.dirname(BG_DEPLOY),
    env: { ...env, STUB_INTERRUPT: interrupt, STUB_SIGNAL: signal },
    encoding: 'utf8',
    timeout: 60_000,
  })
  assert.ok(fs.existsSync(path.join(env.STUB_STATE, 'interrupted')), `never got to ${interrupt}\n${res.stdout}`)
}

test('bg-deploy.sh finishes the switch, or restarts the old leader, when it is interrupted after SIGUSR1', async (t) => {
  for (const [interrupt, signal, leader, stubs] of [
    ['kill --signal=USR1', 'INT', 'green'],
    ['logs*vm2api-blue', 'HUP', 'green'], // waiting for the release
    ['kill --signal=USR2', 'INT', 'green'],
    ['kill --signal=TERM', 'HUP', 'green'], // traffic is on green, nothing watches the drain yet
    ['sleep 0.5', 'INT', 'blue', { STUB_USR2: 'fails' }], // waiting for an activation which never comes
  ]) {
    await t.test(`${signal} at ${interrupt}`, async (t) => {
      const { bin, state, project, env } = bgDeployStubs(t)
      fs.writeFileSync(path.join(project, 'bluegreen', 'active'), 'blue\n')
      fs.writeFileSync(path.join(state, 'running', 'vm2api-blue'), 'id-0 first\n')
      fs.writeFileSync(path.join(state, 'role-vm2api-blue'), 'leader\n')
      fs.mkdirSync(path.join(project, 'data', 'run'), { recursive: true })
      fs.writeFileSync(path.join(bin, 'socat'), '#!/bin/sh\nexit 0\n', { mode: 0o755 })
      // The drain watcher outlives the script, so it must not inherit ignored signals: 143 is "ended by TERM".
      const nohup = `#!/bin/sh\nsh -c 'kill -TERM $$'\necho "watcher $?$([ -x "$2" ] || echo " no $2")" >>"$STUB_STATE/calls"\n`
      fs.writeFileSync(path.join(bin, 'nohup'), nohup, { mode: 0o755 })
      env.BG_HAPROXY_STATE = path.join(state, 'server-state')
      runInterrupted({ ...env, STUB_USR1: 'released', STUB_USR2: 'activated', ...stubs }, [], interrupt, signal)
      const log = fs.readFileSync(path.join(project, 'bluegreen', 'deploy.log'), 'utf8')
      const leaders = ['blue', 'green'].filter(
        (color) =>
          finalRun(state, `vm2api-${color}`) !== null &&
          fs.readFileSync(path.join(state, `role-vm2api-${color}`), 'utf8') === 'leader\n',
      )
      assert.deepEqual(leaders, [leader], log)
      assert.equal(fs.readFileSync(path.join(project, 'bluegreen', 'active'), 'utf8'), `${leader}\n`)
      if (leader === 'green') {
        assert.match(log, /traffic on green/)
        // The watcher runs in the background, and may start after the script has ended.
        const readCalls = () => fs.readFileSync(path.join(state, 'calls'), 'utf8')
        for (let i = 0; i < 100 && !/^watcher /m.test(readCalls()); i++) await delay(50)
        assert.match(readCalls(), /^docker kill --signal=TERM vm2api-blue$/m)
        assert.match(readCalls(), /^watcher 143$/m)
      } else {
        assert.match(log, /green did not activate; restarting blue as leader/)
        assert.doesNotMatch(log, /the service is down/)
      }
    })
  }
})

test('bg-deploy.sh --restart leaves the colour running when it is interrupted', async (t) => {
  for (const [interrupt, signal, stubs, message] of [
    ['kill --signal=TERM', 'HUP'],
    ['sleep 1', 'INT'], // waiting for the old container to exit
    ['stop -t', 'HUP'],
    ['up -d', 'INT'], // the old container is gone, the new one is not there yet
    ['sleep 1', 'INT', { STUB_UP: 'fails' }, /could not recreate blue; started vm2api-blue again/],
  ]) {
    await t.test(`${signal} at ${interrupt} ${JSON.stringify(stubs ?? {})}`, (t) => {
      const { state, project, env } = bgDeployStubs(t)
      fs.writeFileSync(path.join(project, 'bluegreen', 'active'), 'blue\n')
      fs.writeFileSync(path.join(state, 'running', 'vm2api-blue'), 'id-0 first\n')
      runInterrupted({ ...env, ...stubs }, ['--restart'], interrupt, signal)
      const log = fs.readFileSync(path.join(project, 'bluegreen', 'deploy.log'), 'utf8')
      assert.equal(finalRun(state, 'vm2api-blue') ?? 'down', 'id-0 run-1', log)
      if (message) assert.match(log, message)
    })
  }
})

test('bg-deploy.sh finishes, and writes deploy.log, when nobody reads its output', (t) => {
  for (const [args, last] of [
    [['--restart'], /restart done: blue/],
    [[], /drain watcher running/],
  ]) {
    const { bin, state, project, env } = bgDeployStubs(t)
    fs.writeFileSync(path.join(project, 'bluegreen', 'active'), 'blue\n')
    fs.writeFileSync(path.join(state, 'running', 'vm2api-blue'), 'id-0 first\n')
    fs.writeFileSync(path.join(state, 'role-vm2api-blue'), 'leader\n')
    fs.mkdirSync(path.join(project, 'data', 'run'), { recursive: true })
    for (const name of ['socat', 'nohup'])
      fs.writeFileSync(path.join(bin, name), '#!/bin/sh\nexit 0\n', { mode: 0o755 })
    // The reader has already gone when the script starts.
    const res = spawnSync('bash', ['-c', 'exec 3> >(:); wait $!; exec bash "$@" >&3 2>&3', 'job', BG_DEPLOY, ...args], {
      env: {
        ...env,
        STUB_USR1: 'released',
        STUB_USR2: 'activated',
        BG_HAPROXY_STATE: path.join(state, 'server-state'),
      },
      timeout: 60_000,
    })
    const log = fs.readFileSync(path.join(project, 'bluegreen', 'deploy.log'), 'utf8')
    assert.match(log, last, `${args} ended with ${res.status}`)
    assert.equal(res.status, 0, log)
  }
})

async function until(what, check) {
  for (let i = 0; i < 600; i++) {
    if (check()) return
    await delay(50)
  }
  assert.fail(`never happened: ${what}`)
}

/** Start the script and leave it in the docker command which matches `hold`. */
async function startHeld({ state, env, held }, args, hold) {
  const child = spawn('bash', [BG_DEPLOY, ...args], { env: { ...env, STUB_HOLD: hold }, stdio: 'ignore' })
  const exited = once(child, 'exit')
  held.push(exited)
  const release = () => fs.writeFileSync(path.join(state, 'go'), '')
  await until(`docker ${hold}`, () => fs.existsSync(path.join(state, 'held')))
  return { child, exited, release }
}

const REFUSED = /still running.*nothing was changed[\s\S]*--status[\s\S]*deploy\.log[\s\S]*rollback-/

function blueRuns({ state, project }) {
  fs.writeFileSync(path.join(project, 'bluegreen', 'active'), 'blue\n')
  fs.writeFileSync(path.join(project, '.env'), 'VM2API_DB_DRIVER=postgres\n')
  fs.writeFileSync(path.join(state, 'running', 'vm2api-blue'), 'id-0 first\n')
  fs.writeFileSync(path.join(state, 'role-vm2api-blue'), 'leader\n')
  fs.mkdirSync(path.join(project, 'data', 'run'), { recursive: true })
}

test('bg-deploy.sh refuses to start, and a rollback does as well, while a restart is running', async (t) => {
  const stubs = bgDeployStubs(t)
  const { bin, state, project, env } = stubs
  blueRuns(stubs)
  fs.writeFileSync(path.join(bin, 'socat'), '#!/bin/sh\nexit 0\n', { mode: 0o755 })
  const { exited, release } = await startHeld(stubs, ['--restart'], ' up -d ')
  const files = [path.join(state, 'calls'), path.join(project, '.env'), path.join(project, 'bluegreen', 'deploy.log')]
  const read = () => files.map((file) => fs.readFileSync(file, 'utf8'))
  const before = read()
  const run = (script, args) => spawnSync('bash', [script, ...args], { env, encoding: 'utf8', timeout: 20_000 })
  for (const args of [[], ['--wait'], ['--restart'], ['--cutover', 'blue', 'green'], ['--bootstrap']]) {
    const res = run(BG_DEPLOY, args)
    assert.notEqual(res.status, 0, `${args}`)
    assert.match(res.stderr, REFUSED, `${args}`)
    assert.deepEqual(read(), before, `${args}`)
  }
  const rollback = run(path.join(ROOT, 'deploy/replace-db-to-pg.sh'), ['--dir', project, '--rollback'])
  assert.notEqual(rollback.status, 0)
  assert.match(rollback.stderr, /还没做完.*什么都没有改[\s\S]*--status[\s\S]*deploy\.log[\s\S]*rollback-/)
  assert.deepEqual(read(), before)
  const status = run(BG_DEPLOY, ['--status'])
  assert.equal(status.status, 0, status.stderr)
  assert.match(status.stdout, /^active=blue /)
  release()
  assert.deepEqual(await exited, [0, null])
  assert.equal(run(BG_DEPLOY, ['--restart']).status, 0, 'free again')
})

test('bg-deploy.sh is still refused when the script was killed but its critical part goes on', async (t) => {
  const stubs = bgDeployStubs(t)
  const { state, env } = stubs
  blueRuns(stubs)
  const { child, exited, release } = await startHeld(stubs, ['--restart'], ' up -d ')
  child.kill('SIGKILL')
  await exited
  const restart = () => spawnSync('bash', [BG_DEPLOY, '--restart'], { env, encoding: 'utf8', timeout: 20_000 })
  const refused = restart()
  assert.equal(refused.status, 1)
  assert.match(refused.stderr, REFUSED)
  release()
  let last
  await until('the lock is free again', () => !REFUSED.test((last = restart()).stderr))
  assert.equal(last.status, 0, last.stderr)
  assert.equal(finalRun(state, 'vm2api-blue'), 'id-0 run-2', 'the killed one finished, then one more')
})

test('bg-deploy.sh can restart while an earlier deploy still watches the drain', async (t) => {
  const stubs = bgDeployStubs(t)
  const { bin, state, project, env } = stubs
  blueRuns(stubs)
  fs.writeFileSync(path.join(bin, 'socat'), '#!/bin/sh\nexit 0\n', { mode: 0o755 })
  Object.assign(env, { BG_HAPROXY_STATE: path.join(state, 'server-state'), STUB_USR1: 'released' })
  Object.assign(env, { STUB_USR2: 'activated', STUB_TERM: 'exits' })
  const { exited, release } = await startHeld(stubs, [], 'docker wait vm2api-blue')
  assert.deepEqual(await exited, [0, null])
  const res = spawnSync('bash', [BG_DEPLOY, '--restart'], { env, encoding: 'utf8', timeout: 20_000 })
  assert.equal(res.status, 0, res.stderr)
  const log = () => fs.readFileSync(path.join(project, 'bluegreen', 'deploy.log'), 'utf8')
  assert.doesNotMatch(log(), /blue exited/, 'the watcher was still there')
  release()
  await until('the watcher is done', () => /exit helper refresh finished/.test(log()))
})

/** A single container, and an haproxy which starts late, and stays: it must not keep the lock. */
function bootstrapStubs(t) {
  let pid
  // Registered first, because the directory is removed by a later hook.
  t.after(() => fs.existsSync(pid) && process.kill(Number(fs.readFileSync(pid, 'utf8'))))
  const stubs = bgDeployStubs(t)
  const { bin, state, project, env } = stubs
  pid = path.join(state, 'haproxy')
  fs.writeFileSync(path.join(state, 'running', 'vm2api'), 'id-0 first\n')
  fs.writeFileSync(path.join(bin, 'haproxy'), '#!/bin/sh\nexit 0\n', { mode: 0o755 })
  const socat = `#!/usr/bin/env bash
read -r line
[[ -e $STUB_STATE/haproxy ]] || exit 1
[[ $line != show* ]] || printf '3 app %s 2 0\\n' '1 blue x' '2 green x'
`
  fs.writeFileSync(path.join(bin, 'socat'), socat, { mode: 0o755 })
  const reload = `#!/usr/bin/env bash
echo $(($(ps -o pgid= -p $$) == $$)) >"$STUB_STATE/detached"
/bin/sleep 20 &
echo $! >"$STUB_STATE/haproxy"
`
  fs.writeFileSync(path.join(bin, 'reload'), reload, { mode: 0o755 })
  env.BG_HAPROXY_CFG = path.join(project, 'haproxy.cfg')
  fs.writeFileSync(env.BG_HAPROXY_CFG, '  server blue 127.0.0.1:8788\n  server green 127.0.0.1:8789\n')
  Object.assign(env, { BG_HAPROXY_RELOAD: 'reload', BG_HAPROXY_STATE: path.join(state, 'server-state') })
  return stubs
}

test('bg-deploy.sh --bootstrap leaves a control plane running when it is interrupted or blue does not come up', async (t) => {
  for (const [interrupt, signal, stubs] of [
    ['stop -t', 'INT'],
    ['up -d', 'HUP'], // the single container is stopped, blue is not there yet
    ['sleep 1', 'INT', { STUB_HEALTH: 'fails' }], // waiting for blue, which never answers
    [null, null, { STUB_UP: 'fails' }],
    [null, null, { STUB_HEALTH: 'fails', STUB_END: 'fails' }], // the single container is still exiting
    [null, null, { STUB_UP: 'fails', STUB_BLOCK: 'bluegreen/container' }],
  ]) {
    await t.test(`${signal} at ${interrupt} ${JSON.stringify(stubs ?? {})}`, async (t) => {
      const { state, project, env } = bootstrapStubs(t)
      const file = (...names) => path.join(project, ...names)
      fs.writeFileSync(file('bluegreen', 'container'), 'vm2api\n')
      const run = (args, extra) =>
        spawnSync('bash', [BG_DEPLOY, ...args], { env: { ...env, ...extra }, encoding: 'utf8', timeout: 30_000 })
      if (interrupt) runInterrupted({ ...env, ...stubs }, ['--bootstrap'], interrupt, signal)
      else assert.equal(run(['--bootstrap'], stubs).status, 1)
      const log = fs.readFileSync(file('bluegreen', 'deploy.log'), 'utf8')
      const running = fs.readdirSync(path.join(state, 'running'))
      if (stubs) {
        assert.deepEqual(running, ['vm2api'], log)
        assert.equal(finalRun(state, 'vm2api') === 'id-0 first', false, 'stopped, then started again')
        assert.match(log, /FAILED: .*\n(.*could not restore .*\n)?.*started vm2api again/)
        assert.equal(fs.existsSync(file('data', 'run', 'bg-active-blue')), false)
        assert.equal(fs.existsSync(file('bluegreen', 'active')), false)
        if (stubs.STUB_BLOCK) assert.match(log, /could not restore .*container/)
        else assert.equal(fs.readFileSync(file('bluegreen', 'container'), 'utf8'), 'vm2api\n')
      } else {
        assert.deepEqual(running, ['vm2api-blue'], log)
        assert.equal(fs.existsSync(path.join(state, 'stopped', 'vm2api')), false, 'the single container is removed')
        assert.match(log, /bootstrap done: blue/)
        assert.equal(fs.readFileSync(file('bluegreen', 'container'), 'utf8'), 'vm2api-blue\n')
        assert.equal(fs.readFileSync(path.join(state, 'detached'), 'utf8'), '1\n', 'no terminal to ask for a password')
        const next = run(['--restart'])
        assert.equal(next.status, 0, next.stderr)
      }
    })
  }
  for (const [name, blocked, reload, status] of [
    ['deploy.log cannot be written', 'deploy.log', 'reload', 0],
    ['bluegreen/container cannot be written', 'container', 'reload', 1],
    ['haproxy does not start', null, 'false', 1],
  ]) {
    await t.test(name, (t) => {
      const { state, project, env } = bootstrapStubs(t)
      if (blocked) fs.mkdirSync(path.join(project, 'bluegreen', blocked))
      env.BG_HAPROXY_RELOAD = reload
      const res = spawnSync('bash', [BG_DEPLOY, '--bootstrap'], { env, encoding: 'utf8', timeout: 30_000 })
      assert.equal(res.status, status, res.stderr)
      if (blocked === 'container') {
        assert.equal(finalRun(state, 'vm2api'), 'id-0 first', 'never stopped')
        assert.equal(fs.existsSync(path.join(project, 'data', 'run', 'bg-active-blue')), false)
      } else {
        assert.deepEqual(fs.readdirSync(path.join(state, 'running')), ['vm2api-blue'], res.stderr)
        if (status) assert.match(res.stderr, /FAILED: false .*do not run --bootstrap again/)
        else assert.match(res.stderr, /bootstrap done: blue/)
      }
    })
  }
})
