#include <cstdio>
#include <exception>
#include <memory>
#include <vector>

#include "suite_headers.inc"

#include "shims.h"

void golden_run(int (*wanted)(void *context, const char *name), const char *test) {
  static TestHost host(nullptr, 640, 480, 256, 256);
  TestSuite::Config config{false, false, 0, nullptr};
  std::vector<std::function<std::shared_ptr<TestSuite>()>> suites;
#define REG_TEST(NAME) suites.push_back([&] { return std::make_shared<NAME>(host, "e:", config); });
#include "suite_list.inc"
  for (auto &make : suites) {
    auto suite = make();
    if (!wanted(nullptr, suite->Name().c_str())) continue;
    try {
      suite->Initialize();
    } catch (const std::exception &e) {
      printf("%s: not started: %s\n", suite->Name().c_str(), e.what());
      continue;
    }
    for (auto &name : suite->TestNames()) {
      if (test && name.find(test) == std::string::npos) continue;
      try {
        suite->Run(name);
      } catch (const std::exception &e) {
        printf("%s/%s: %s\n", suite->Name().c_str(), name.c_str(), e.what());
      }
    }
    try {
      suite->Deinitialize();
    } catch (const std::exception &) {
    }
  }
}
