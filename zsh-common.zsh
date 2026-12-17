command -v starship >/dev/null && eval "$(starship init zsh)" && unset RPROMPT

alias ..="cd .."
alias ...="cd ../.."
alias ....="cd ../../.."
alias .....="cd ../../../.."

export HISTFILE="$HOME/.zsh_history"
export HISTSIZE=9999999
export SAVEHIST=$HISTSIZE

# manually import history with `fc -RI`
unsetopt SHARE_HISTORY
setopt INC_APPEND_HISTORY
setopt HIST_FIND_NO_DUPS
setopt HIST_IGNORE_SPACE
setopt HIST_REDUCE_BLANKS

export WWW_HOME="https://duckduckgo.com/lite"
export EDITOR="vim"

alias ls='ls --color=auto'
alias grep='grep --color=auto'

source $HOME/.z.sh

[ -d ~/.cargo/bin ] && export PATH=$PATH:~/.cargo/bin
[ -d ~/.config/zed/zed-pr-review/target/release ] && export PATH=$PATH:~/.config/zed/zed-pr-review/target/release

set -o emacs

bindkey '^[[3~' delete-char
bindkey '^[[1;5D' backward-word
bindkey '^[[1;5C' forward-word

autoload -Uz compinit
compinit
source <(COMPLETE=zsh jj)
