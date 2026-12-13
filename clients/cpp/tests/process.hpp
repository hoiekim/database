// Other programs for the tests: the server, its `role` command, and this
// test program again in a process of its own. POSIX only.

#ifndef HOIE_DATABASE_TESTS_PROCESS_HPP
#define HOIE_DATABASE_TESTS_PROCESS_HPP

#include <fcntl.h>
#include <signal.h>
#include <spawn.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

#include <cerrno>
#include <chrono>
#include <cstdlib>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <map>
#include <optional>
#include <sstream>
#include <stdexcept>
#include <string>
#include <thread>
#include <vector>

extern char** environ;

namespace proc {

/// A new, empty directory under the system's directory for temporary
/// files.
inline std::string temp_dir(const std::string& prefix) {
    std::string pattern = (std::filesystem::temp_directory_path() / (prefix + "XXXXXX")).string();
    std::vector<char> buf(pattern.begin(), pattern.end());
    buf.push_back('\0');
    if (::mkdtemp(buf.data()) == nullptr) {
        throw std::runtime_error("cannot make a temporary directory: " + std::string(std::strerror(errno)));
    }
    return std::string(buf.data());
}

inline std::string read_file(const std::string& path) {
    std::ifstream in(path, std::ios::binary);
    std::ostringstream text;
    text << in.rdbuf();
    return text.str();
}

/// Starts `program` with `args`, in this process's environment with
/// `env` put over it, its output and errors appended to the file `log`.
inline pid_t spawn(const std::string& program, const std::vector<std::string>& args, const std::map<std::string, std::string>& env,
                   const std::string& log) {
    std::vector<std::string> environment;
    for (char** e = environ; *e != nullptr; ++e) {
        std::string entry(*e);
        std::string key = entry.substr(0, entry.find('='));
        if (env.count(key) == 0) environment.push_back(entry);
    }
    for (const auto& [key, value] : env) environment.push_back(key + "=" + value);
    std::vector<std::string> argv_strings{program};
    argv_strings.insert(argv_strings.end(), args.begin(), args.end());
    std::vector<char*> argv, envp;
    for (std::string& a : argv_strings) argv.push_back(a.data());
    argv.push_back(nullptr);
    for (std::string& e : environment) envp.push_back(e.data());
    envp.push_back(nullptr);

    posix_spawn_file_actions_t actions;
    posix_spawn_file_actions_init(&actions);
    posix_spawn_file_actions_addopen(&actions, 0, "/dev/null", O_RDONLY, 0);
    posix_spawn_file_actions_addopen(&actions, 1, log.c_str(), O_WRONLY | O_CREAT | O_APPEND, 0644);
    posix_spawn_file_actions_adddup2(&actions, 1, 2);
    pid_t pid = 0;
    int failed = posix_spawn(&pid, program.c_str(), &actions, nullptr, argv.data(), envp.data());
    posix_spawn_file_actions_destroy(&actions);
    if (failed != 0) {
        throw std::runtime_error("cannot start " + program + ": " + std::strerror(failed));
    }
    return pid;
}

/// The exit status of `pid` once it has ended, waiting at most `patience`;
/// none if it is still running then. A process ended by a signal reads as
/// 128 and the signal's number, as a shell has it.
inline std::optional<int> wait(pid_t pid, std::chrono::milliseconds patience) {
    auto deadline = std::chrono::steady_clock::now() + patience;
    for (;;) {
        int status = 0;
        pid_t done = ::waitpid(pid, &status, WNOHANG);
        if (done == pid) {
            if (WIFEXITED(status)) return WEXITSTATUS(status);
            if (WIFSIGNALED(status)) return 128 + WTERMSIG(status);
            return 128;
        }
        if (done < 0 && errno != EINTR) {
            throw std::runtime_error("cannot wait for process " + std::to_string(pid) + ": " + std::strerror(errno));
        }
        if (std::chrono::steady_clock::now() >= deadline) return std::nullopt;
        std::this_thread::sleep_for(std::chrono::milliseconds(20));
    }
}

/// Asks `pid` to stop with SIGTERM, as a service manager does, and kills
/// it if it has not stopped within 30 seconds.
inline void stop(pid_t pid) {
    ::kill(pid, SIGTERM);
    if (!wait(pid, std::chrono::seconds(30))) {
        ::kill(pid, SIGKILL);
        wait(pid, std::chrono::seconds(30));
    }
}

struct Ran {
    int status;
    std::string output;
};

/// Runs `program` to its end and returns its exit status and what it
/// wrote. One that has not ended within `patience` is killed, and is an
/// error.
inline Ran run(const std::string& program, const std::vector<std::string>& args, const std::map<std::string, std::string>& env,
               std::chrono::milliseconds patience = std::chrono::seconds(60)) {
    std::string dir = temp_dir("database-cpp-run-");
    std::string log = dir + "/output";
    pid_t pid = spawn(program, args, env, log);
    std::optional<int> status = wait(pid, patience);
    if (!status) {
        ::kill(pid, SIGKILL);
        wait(pid, std::chrono::seconds(30));
    }
    std::string output = read_file(log);
    std::filesystem::remove_all(dir);
    if (!status) {
        throw std::runtime_error(program + " did not end within " + std::to_string(patience.count()) + " ms; it wrote: " + output);
    }
    return Ran{*status, output};
}

}  // namespace proc

#endif
