/* execve, not a shell or a name-sorted map, supplies the exact test vector. */
#include <stdio.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char **argv) {
    if (argc < 3) return 2;
    char *plain[] = {"B=1", "A=2", "HOME=.", "SHELL=/bin/sh", NULL};
    char *reverse[] = {"A=2", "B=1", "HOME=.", "SHELL=/bin/sh", NULL};
    char *bytes[] = {"B=1", "A=2", "ODD=\xff\xfe", "\xf0=bad", "EMPTY=", "MORE=a=b", "HOME=.", "SHELL=/bin/sh", NULL};
    char *raw[] = {"B=1", "B=2", "no_separator", "=special", "", "HOME=.", "SHELL=/bin/sh", NULL};
    char **environment = !strcmp(argv[1], "reverse") ? reverse :
                         !strcmp(argv[1], "bytes") ? bytes :
                         !strcmp(argv[1], "raw") ? raw : plain;
    execve(argv[2], argv + 2, environment);
    perror("execve");
    return 3;
}
