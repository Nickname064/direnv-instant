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

# Put $env.DIRENV_INSTANT.status? anywhere in your left or right prompt. It is
# the only place the direnv status is shown.
#
# Optional: $env.DIRENV_INSTANT.renderer = {|s| ... } returns the text to show.
# `s.state` is loading, ready, pending (press Enter), failed or cancelled.
# `s.elapsed` and `s.step` are filled in while loading.

def _direnv_instant_slot []: nothing -> string {
    (char --unicode e0d1) + "direnv" + (char --unicode e0d1)
}

def _direnv_instant_default [s: record]: nothing -> string {
    match $s.state {
        "loading" => $"(ansi yellow)direnv … ($s.elapsed)s"
        "ready" => $"(ansi green)direnv ✓"
        "pending" => $"(ansi cyan)direnv ↵"
        "failed" => $"(ansi red)direnv ✗"
        "cancelled" => $"(ansi dark_gray)direnv ○"
        _ => ""
    }
}

def _direnv_instant_badge [status: record]: nothing -> string {
    if ($status.state? | is-empty) { return "" }
    let state = match $status.state {
        "loading" => (if $status.slow? == true { "loading" } else { "ready" })
        "loaded" | "unchanged" => "ready"
        "abandoned" => "cancelled"
        $other => $other
    }
    let s = {state: $state, elapsed: ($status.elapsed? | default 0), step: ($status.step? | default "")}
    let render = $env.DIRENV_INSTANT?.renderer?
    let text = if $render == null {
        _direnv_instant_default $s
    } else {
        # A broken closure must not break the prompt.
        try { do $render $s } catch { _direnv_instant_default $s }
    }
    if ($text | is-empty) { "" } else { $"($text)(ansi reset)" }
}

def _direnv_instant_template [side: string]: nothing -> string {
    let prompt = if $side == "left" { $env.__DIRENV_INSTANT_LEFT? } else { $env.__DIRENV_INSTANT_RIGHT? }
    let text = if ($prompt | describe) == "closure" { do $prompt } else { $prompt }
    $text | default "" | into string
}

# An empty status also takes one following space with it, if there is one.
def _direnv_instant_fill [template: string, badge: string]: nothing -> string {
    let slot = (_direnv_instant_slot)
    if ($badge | is-empty) {
        $template | str replace --all $"($slot) " "" | str replace --all $slot ""
    } else {
        $template | str replace --all $slot $badge
    }
}

def _direnv_instant_prompt [side: string]: nothing -> string {
    let template = (_direnv_instant_template $side)
    if not ($template | str contains (_direnv_instant_slot)) { return $template }
    _direnv_instant_fill $template (_direnv_instant_badge (^direnv-instant status | from json))
}

def --env _direnv_instant_untick [] {
    let id = $env.__DIRENV_INSTANT_JOB?
    if $id != null {
        try { job kill $id }
        hide-env __DIRENV_INSTANT_JOB
    }
}

# Refill the placeholder every second while a slow load runs. Your prompt is
# rendered once, so an expensive theme is not re-run.
def --env _direnv_instant_tick [] {
    _direnv_instant_untick
    if (^direnv-instant status | from json).state? != "loading" { return }
    let left = (_direnv_instant_template "left")
    let right = (_direnv_instant_template "right")
    $env.__DIRENV_INSTANT_JOB = (job spawn --auto-kill {
        let push = {|status|
            let badge = (_direnv_instant_badge $status)
            if ($left | str contains (_direnv_instant_slot)) {
                commandline set-prompt (_direnv_instant_fill $left $badge)
            }
            if ($right | str contains (_direnv_instant_slot)) {
                commandline set-prompt --right (_direnv_instant_fill $right $badge)
            }
        }
        mut shown = false
        loop {
            sleep 1sec
            let status = (^direnv-instant status | from json)
            if ($status.state? | default "") != "loading" {
                if $shown {
                    let state = if $status.state? in ["loaded" "unchanged"] { "pending" } else { $status.state? }
                    do $push {state: $state}
                }
                break
            }
            if $status.slow {
                do $push $status
                $shown = true
            }
        }
    })
}

# Source this file after your prompt theme so its prompts are kept.
# needs Nushell 0.117 or later for `commandline set-prompt`.
export-env {
    $env.DIRENV_INSTANT = ($env.DIRENV_INSTANT? | default {} | merge {status: (_direnv_instant_slot)})
    $env.__DIRENV_INSTANT_RIGHT = ($env.PROMPT_COMMAND_RIGHT? | default $env.config.prompt?.right?)
    $env.__DIRENV_INSTANT_LEFT = ($env.PROMPT_COMMAND? | default $env.config.prompt?.left?)
    $env.PROMPT_COMMAND_RIGHT = {|| _direnv_instant_prompt "right" }
    # Leave Nushell's built-in left prompt alone if nothing else set one.
    if $env.__DIRENV_INSTANT_LEFT != null {
        $env.PROMPT_COMMAND = {|| _direnv_instant_prompt "left" }
    }
    $env.config.hooks.pre_prompt = ($env.config.hooks.pre_prompt | append { _direnv_instant_tick })
    $env.config.hooks.pre_execution = ($env.config.hooks.pre_execution | append { _direnv_instant_untick })
}
