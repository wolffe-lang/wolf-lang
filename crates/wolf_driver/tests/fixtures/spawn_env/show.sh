# Prints each named variable of its own environment, or says it is unset.
# Run as `/bin/sh show.sh NAME...`; every command in it is a shell builtin.
for n in "$@"; do
    if eval "[ \"\${$n+set}\" = set ]"; then
        eval "printf '%s=<%s>;' \"$n\" \"\$$n\""
    else
        printf '%s unset;' "$n"
    fi
done
