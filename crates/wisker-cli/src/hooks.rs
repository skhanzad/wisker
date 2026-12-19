//! Shell integration scripts printed by `wisker init <shell>`.
//!
//! Each hook records every command (with exit code, directory and duration) into
//! wisker's history in the background, so predictions learn from all of your shells,
//! and binds Ctrl+Space to "insert wisker's prediction for the current line".
//! Commands are handed over through environment variables, never through argument
//! quoting.

pub const BASH: &str = r#"# wisker shell integration for bash. Add to ~/.bashrc:
#   eval "$(wisker init bash)"
__wisker_bin="$(command -v wisker)"
__wisker_last_num=""
__wisker_ready=""
__wisker_prompt() {
  local ec=$?
  local line
  line=$(HISTTIMEFORMAT= builtin history 1)
  if [[ $line =~ ^[[:space:]]*([0-9]+)[*]?[[:space:]]+(.*)$ ]]; then
    local num=${BASH_REMATCH[1]} cmd=${BASH_REMATCH[2]}
    if [[ $num != "$__wisker_last_num" ]]; then
      __wisker_last_num=$num
      if [[ -n $__wisker_ready && -n $__wisker_bin ]]; then
        (WISKER_CMD="$cmd" WISKER_CWD="$PWD" "$__wisker_bin" record --exit "$ec" --shell bash >/dev/null 2>&1 &)
      fi
    fi
  fi
  __wisker_ready=1
  return $ec
}
__wisker_complete() {
  local s
  s=$(WISKER_BUFFER="$READLINE_LINE" "$__wisker_bin" predict --buffer-env --plain -n 1 2>/dev/null)
  if [[ -n $s ]]; then READLINE_LINE=$s; READLINE_POINT=${#READLINE_LINE}; fi
}
if [[ $PROMPT_COMMAND != *__wisker_prompt* ]]; then
  PROMPT_COMMAND="__wisker_prompt${PROMPT_COMMAND:+;$PROMPT_COMMAND}"
fi
bind -x '"\C-@": __wisker_complete' 2>/dev/null
"#;

pub const ZSH: &str = r#"# wisker shell integration for zsh. Add to ~/.zshrc:
#   eval "$(wisker init zsh)"
zmodload zsh/datetime 2>/dev/null
typeset -g __wisker_bin=${commands[wisker]:-wisker}
typeset -g __wisker_cmd=""
typeset -g __wisker_t0=0
__wisker_preexec() { __wisker_cmd=$1; __wisker_t0=$EPOCHREALTIME; }
__wisker_precmd() {
  local ec=$?
  [[ -z $__wisker_cmd ]] && return $ec
  local dur=$(( (EPOCHREALTIME - __wisker_t0) * 1000 ))
  WISKER_CMD=$__wisker_cmd WISKER_CWD=$PWD "$__wisker_bin" record --exit $ec --duration ${dur%.*} --shell zsh &>/dev/null &!
  __wisker_cmd=""
  return $ec
}
autoload -Uz add-zsh-hook
add-zsh-hook preexec __wisker_preexec
precmd_functions=(__wisker_precmd ${precmd_functions:#__wisker_precmd})
__wisker_complete() {
  local s
  s=$(WISKER_BUFFER=$BUFFER "$__wisker_bin" predict --buffer-env --plain -n 1 2>/dev/null)
  if [[ -n $s ]]; then BUFFER=$s; CURSOR=${#BUFFER}; fi
}
zle -N __wisker_complete
bindkey '^@' __wisker_complete
"#;

pub const FISH: &str = r#"# wisker shell integration for fish. Add to ~/.config/fish/config.fish:
#   wisker init fish | source
function __wisker_postexec --on-event fish_postexec
    set -l ec $status
    set -l dur $CMD_DURATION
    WISKER_CMD=$argv[1] WISKER_CWD=$PWD command wisker record --exit $ec --duration $dur --shell fish >/dev/null 2>&1 &
    disown 2>/dev/null
end
function __wisker_complete
    set -l s (WISKER_BUFFER=(commandline) command wisker predict --buffer-env --plain -n 1 2>/dev/null)
    if test -n "$s"
        commandline -r -- $s
        commandline -f end-of-line
    end
end
bind ctrl-space __wisker_complete 2>/dev/null; or bind -k nul __wisker_complete
"#;

pub const PWSH: &str = r#"# wisker shell integration for PowerShell (5.1 and 7+). Add to $PROFILE:
#   Invoke-Expression (& wisker init pwsh | Out-String)
$global:__WiskerBin = (Get-Command wisker -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1).Source
$global:__WiskerLastId = (Get-History -Count 1).Id
$global:__WiskerPrompt = $function:prompt
function global:prompt {
    $ok = $?
    $code = $global:LASTEXITCODE
    $h = Get-History -Count 1
    if ($global:__WiskerBin -and $h -and $h.Id -ne $global:__WiskerLastId) {
        $global:__WiskerLastId = $h.Id
        $exit = if ($ok) { 0 } elseif ($code -is [int] -and $code -ne 0) { $code } else { 1 }
        $ms = [int64]($h.EndExecutionTime - $h.StartExecutionTime).TotalMilliseconds
        $psi = New-Object System.Diagnostics.ProcessStartInfo
        $psi.FileName = $global:__WiskerBin
        $psi.Arguments = "record --exit $exit --duration $ms --shell pwsh"
        $psi.UseShellExecute = $false
        $psi.CreateNoWindow = $true
        $psi.EnvironmentVariables['WISKER_CMD'] = $h.CommandLine
        $psi.EnvironmentVariables['WISKER_CWD'] = $PWD.ProviderPath
        try { [void][System.Diagnostics.Process]::Start($psi) } catch { }
    }
    $global:LASTEXITCODE = $code
    & $global:__WiskerPrompt
}
if (Get-Module PSReadLine) {
    Set-PSReadLineKeyHandler -Chord 'Ctrl+Spacebar' -BriefDescription 'WiskerPredict' -Description 'Insert the wisker prediction for the current line' -ScriptBlock {
        $line = $null; $cursor = $null
        [Microsoft.PowerShell.PSConsoleReadLine]::GetBufferState([ref]$line, [ref]$cursor)
        $env:WISKER_BUFFER = $line
        $s = & $global:__WiskerBin predict --buffer-env --plain -n 1 2>$null | Select-Object -First 1
        Remove-Item Env:WISKER_BUFFER -ErrorAction SilentlyContinue
        if ($s) { [Microsoft.PowerShell.PSConsoleReadLine]::Replace(0, $line.Length, $s) }
    }
}
"#;

pub fn script(shell: &str) -> Option<&'static str> {
    Some(match shell.to_ascii_lowercase().as_str() {
        "bash" => BASH,
        "zsh" => ZSH,
        "fish" => FISH,
        "pwsh" | "powershell" | "ps" => PWSH,
        _ => return None,
    })
}
