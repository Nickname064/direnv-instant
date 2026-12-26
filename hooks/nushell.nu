# direnv-instant hook for Nushell.
#
# Nushell has no signal-trap mechanism, so unlike the bash/zsh/fish hooks
# this one cannot react to SIGUSR1 from the daemon. Instead it polls the
# env file at pre_prompt and pre_execution. The binary speaks JSON because
# `source` in nu is parse-time and cannot evaluate dynamic command output.
#
# All env mutations happen in a single `--env` def call to dodge a nushell
# quirk where hide-env after load-env across separate `--env` defs in the
# same call chain does not propagate.

def _direnv_instant_load_file [path: string]: nothing -> record {
    if ($path | is-empty) or not ($path | path exists) { return {} }
    open --raw $path | from json | default {}
}

def --env _direnv_instant_apply [data: record] {
    let entries = ($data | transpose key val)
    let to_load = (
        $entries | where val != null
        | reduce -f {} {|it acc| $acc | upsert $it.key $it.val }
    )
    let to_unset = ($entries | where val == null | get key)
    for k in $to_unset { hide-env --ignore-errors $k }
    if not ($to_load | is-empty) { load-env $to_load }
}

# Only failures are printed; everything else is up to your prompt. This runs
# from shell hooks, so nothing is printed over a foreground program.
def --env _direnv_instant_report [status: record] {
    if ($status.state? | default "") != "failed" { return }
    if $status.tail == ($env.__DIRENV_INSTANT_SEEN? | default "") { return }
    $env.__DIRENV_INSTANT_SEEN = $status.tail
    print --stderr $"direnv: failed\n($status.tail)"
}

def _direnv_instant_envrc []: nothing -> string {
    mut dir = $env.PWD
    loop {
        if ($dir | path join ".envrc" | path exists) { return $dir }
        let parent = ($dir | path dirname)
        if $parent == $dir { return "" }
        $dir = $parent
    }
    ""
}

def _direnv_instant_stamp [dir: string]: nothing -> record {
    {dir: $dir, modified: (%ls -D ($dir | path join ".envrc") | get 0.modified)}
}

# Remember the stop, or the next prompt would start the load again. It lasts
# until this shell leaves the directory or .envrc changes.
def --env "direnv-instant stop" [] {
    let dir = (_direnv_instant_envrc)
    ^direnv-instant stop
    if $dir != "" { $env.__DIRENV_INSTANT_STOPPED = (_direnv_instant_stamp $dir) }
}

def _direnv_instant_stopped []: nothing -> bool {
    let stopped = $env.__DIRENV_INSTANT_STOPPED?
    if $stopped == null { return false }
    let dir = (_direnv_instant_envrc)
    $dir != "" and (_direnv_instant_stamp $dir) == $stopped
}

def --env _direnv_instant_hook [] {
    $env.DIRENV_INSTANT_SHELL = "nu"
    $env.DIRENV_INSTANT_SHELL_PID = ($nu.pid | into string)
    # Read before `start`, which may begin a new run and replace the state.
    let before = (^direnv-instant status | from json)
    let cached = (_direnv_instant_load_file ($env.__DIRENV_INSTANT_ENV_FILE? | default ""))
    let stopped = (_direnv_instant_stopped)
    # Forget a stop once it no longer applies.
    if not $stopped { $env.__DIRENV_INSTANT_STOPPED = null }
    let raw = if $stopped { "" } else { ^direnv-instant start | str trim }
    let state = if ($raw | is-empty) { {} } else { $raw | from json }
    let next_file = ($state.__DIRENV_INSTANT_ENV_FILE? | default ($env.__DIRENV_INSTANT_ENV_FILE? | default ""))
    let fresh = (_direnv_instant_load_file $next_file)
    _direnv_instant_apply ($cached | merge $state | merge $fresh)
    _direnv_instant_report $before
}

export-env {
    $env.config = ($env.config? | default {})
    $env.config.hooks = ($env.config.hooks? | default {})
    $env.config.hooks.pre_prompt = (
        ($env.config.hooks.pre_prompt? | default []) | append { _direnv_instant_hook }
    )
    $env.config.hooks.pre_execution = (
        ($env.config.hooks.pre_execution? | default []) | append { _direnv_instant_hook }
    )
}
