#include <pthread.h>
#include <setjmp.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static void mark(const char *s) {
    write(1, s, strlen(s));
    write(1, "\n", 1);
}

static void on_atexit1(void) { mark("atexit1"); }
static void on_atexit2(void) { mark("atexit2"); }
static void on_quick_exit(void) { mark("at_quick_exit"); }

static void *exit_from_thread(void *arg) {
    exit(3);
}

static void *exit0_from_thread(void *arg) {
    exit(0);
}

static void *return_from_thread(void *arg) {
    mark("thread-returned");
    return NULL;
}

static void *pthread_exit_from_thread(void *arg) {
    mark("thread-pthread-exit");
    pthread_exit(NULL);
}

static int *volatile null_ptr;

static void fault_ud2(void) { __builtin_trap(); }
static void fault_null(void) { *null_ptr = 1; }

static void *fault_thread(void *arg) {
    ((void (*)(void))arg)();
    return NULL;
}

static void *sleeper(void *arg) {
    for (;;)
        sleep(10);
}

static pthread_mutex_t held = PTHREAD_MUTEX_INITIALIZER;
static int full_pipe[2];

static void *lock_holder(void *arg) {
    pthread_mutex_lock(&held);
    flockfile(stdout);
    for (;;)
        sleep(10);
}

static void *blocked_writer(void *arg) {
    static char buf[4096];
    for (;;)
        write(full_pipe[1], buf, sizeof buf);
}

// A worker faults while main sleeps; main must never wake.
static int fault_in_thread(void (*fault)(void)) {
    pthread_t t;
    pthread_create(&t, NULL, fault_thread, (void *)fault);
    sleep(5);
    mark("main-woke");
    return 0;
}

static void install(int sig, void (*handler)(int)) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = handler;
    sigaction(sig, &sa, NULL);
}

static void on_fault_exit(int sig) {
    mark("handler");
    _exit(42);
}

static void on_fault_return(int sig) { mark("handler"); }

static void on_fault_linger(int sig) {
    mark("handler");
    sleep(2);
    _exit(42);
}

static sigjmp_buf recover;

static void on_fault_jump(int sig) { siglongjmp(recover, 1); }

static int recurse(int n) {
    volatile char frame[1024];
    frame[0] = (char)n;
    return recurse(n + 1) + frame[0];
}

static void *late_fault_thread(void *arg) {
    usleep(500000);
    fault_null();
    return NULL;
}

int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "return";
    atexit(on_atexit1);
    atexit(on_atexit2);
    at_quick_exit(on_quick_exit);
    // stdout is a file, so this stays buffered until stdio is flushed.
    printf("stdio-buffered");
    mark("main");
    if (!strcmp(mode, "exit"))
        exit(3);
    if (!strcmp(mode, "_exit"))
        _exit(3);
    if (!strcmp(mode, "quick_exit"))
        quick_exit(3);
    if (!strcmp(mode, "abort"))
        abort();
    if (!strcmp(mode, "thread-exit")) {
        pthread_t t;
        pthread_create(&t, NULL, exit_from_thread, NULL);
        pthread_join(t, NULL);
        return 99;
    }
    if (!strcmp(mode, "thread-exit0") || !strcmp(mode, "thread-finish")) {
        int finish = !strcmp(mode, "thread-finish");
        pthread_t t1, t2;
        if (pthread_create(&t1, NULL, finish ? return_from_thread : exit0_from_thread, NULL))
            mark("create-failed");
        else if (finish)
            // Otherwise the two threads' marks race.
            pthread_join(t1, NULL);
        if (finish && pthread_create(&t2, NULL, pthread_exit_from_thread, NULL))
            mark("create-failed");
        sleep(2);
        mark("main-woke");
        return finish ? 4 : 5;
    }
    if (!strcmp(mode, "thread-ud2"))
        return fault_in_thread(fault_ud2);
    if (!strcmp(mode, "thread-null"))
        return fault_in_thread(fault_null);
    if (!strcmp(mode, "main-ud2")) {
        pthread_t t1, t2;
        pthread_create(&t1, NULL, sleeper, NULL);
        pthread_create(&t2, NULL, sleeper, NULL);
        usleep(100000);
        fault_ud2();
        return 0;
    }
    if (!strcmp(mode, "thread-ud2-locked")) {
        pthread_t t1, t2;
        pipe(full_pipe);
        pthread_create(&t1, NULL, lock_holder, NULL);
        pthread_create(&t2, NULL, blocked_writer, NULL);
        sleep(1);
        return fault_in_thread(fault_ud2);
    }
    if (!strcmp(mode, "handler-exit")) {
        install(SIGILL, on_fault_exit);
        return fault_in_thread(fault_ud2);
    }
    if (!strcmp(mode, "handler-return")) {
        install(SIGSEGV, on_fault_return);
        fault_null();
        return 0;
    }
    if (!strcmp(mode, "handler-longjmp")) {
        install(SIGSEGV, on_fault_jump);
        for (int i = 0; i < 3; i++) {
            if (!sigsetjmp(recover, 1))
                fault_null();
            else
                mark("recovered");
        }
        _exit(7);
    }
    if (!strcmp(mode, "handler-overflow")) {
        install(SIGSEGV, on_fault_return);
        return recurse(0);
    }
    if (!strcmp(mode, "handler-concurrent")) {
        pthread_t t;
        install(SIGSEGV, on_fault_linger);
        pthread_create(&t, NULL, late_fault_thread, NULL);
        return fault_in_thread(fault_null);
    }
    if (!strcmp(mode, "pathconf")) {
        _exit(pathconf("/", _PC_PATH_MAX) > 0 && pathconf("/", _PC_NAME_MAX) > 0 ? 0 : 1);
    }
    return 3;
}
