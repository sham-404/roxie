EXE        := roxie
TARGET     := $(shell rustc --print host-tuple)
WIN_TARGET := x86_64-pc-windows-gnu

# 1. Ask the Rust compiler what the host CPU actually supports
CFG_FEATURES := $(shell rustc --print cfg -C target-cpu=native)

IS_X86_64  := $(if $(findstring target_arch="x86_64",$(CFG_FEATURES)),1,0)
IS_AARCH64 := $(if $(findstring target_arch="aarch64",$(CFG_FEATURES)),1,0)

HAS_AVX512 := $(if $(findstring target_feature="avx512f",$(CFG_FEATURES)),1,0)
HAS_AVX2   := $(if $(findstring target_feature="avx2",$(CFG_FEATURES)),1,0)
HAS_NEON   := $(if $(findstring target_feature="neon",$(CFG_FEATURES)),1,0)

# Base stripping/debug flags to keep it DRY
BASE_FLAGS := -C debuginfo=0 -C strip=symbols
WIN_FLAGS  := -C linker=x86_64-w64-mingw32-gcc -C target-feature=+crt-static -C link-args=-static

# Explicit Architecture Instruction Sets
FLAG_NATIVE      := -C target-cpu=native $(BASE_FLAGS)
FLAG_AVX512      := -C target-cpu=x86-64-v4 -C target-feature=+avx512f,+avx512bw,+avx512dq,+avx512vl,+avx512vnni,+bmi2,+popcnt $(BASE_FLAGS)
FLAG_AVX2        := -C target-cpu=x86-64-v3 -C target-feature=+avx2,+bmi2,+popcnt $(BASE_FLAGS)
FLAG_GENERIC_X86 := -C target-cpu=x86-64-v2 -C target-feature=+popcnt,+sse4.2 $(BASE_FLAGS)
FLAG_NEON        := -C target-cpu=native -C target-feature=+neon $(BASE_FLAGS)
FLAG_GENERIC_ARM := -C target-cpu=generic $(BASE_FLAGS)

# 2. Route to the most powerful available instruction set by Architecture
ifeq ($(IS_X86_64),1)
    ifeq ($(HAS_AVX512),1)
        BEST_TARGET := avx512
        BEST_FLAG   := $(FLAG_AVX512)
    else ifeq ($(HAS_AVX2),1)
        BEST_TARGET := avx2
        BEST_FLAG   := $(FLAG_AVX2)
    else
        BEST_TARGET := generic-x86
        BEST_FLAG   := $(FLAG_GENERIC_X86)
    endif
else ifeq ($(IS_AARCH64),1)
    ifeq ($(HAS_NEON),1)
        BEST_TARGET := neon
        BEST_FLAG   := $(FLAG_NEON)
    else
        BEST_TARGET := generic-arm
        BEST_FLAG   := $(FLAG_GENERIC_ARM)
    endif
else
    # Fallback for completely unknown/exotic architectures
    BEST_TARGET := native
    BEST_FLAG   := $(FLAG_NATIVE)
endif

.PHONY: all auto native avx512 avx2 neon generic-x86 generic-arm \
        win-avx512 win-avx2 win-generic-x86 win-all release \
        spsa pgo clean help

all: auto

auto: ## Automatically detect host CPU and build the fastest version
	@echo "Host Architecture: $(if $(filter 1,$(IS_X86_64)),x86_64,$(if $(filter 1,$(IS_AARCH64)),aarch64,unknown))"
	@echo "Optimal instruction set selected: $(BEST_TARGET)"
	@$(MAKE) $(BEST_TARGET)

native: ## Build with generic native optimizations
	RUSTFLAGS="$(FLAG_NATIVE)" cargo rustc --release --bin $(EXE) -- --emit link=$(EXE)-native

avx512: ## Build explicitly for AVX-512 (x86-64-v4)
	RUSTFLAGS="$(FLAG_AVX512)" cargo rustc --release --bin $(EXE) -- --emit link=$(EXE)-avx512

avx2: ## Build explicitly for AVX2 (x86-64-v3)
	RUSTFLAGS="$(FLAG_AVX2)" cargo rustc --release --bin $(EXE) -- --emit link=$(EXE)-avx2

generic-x86: ## Build explicitly for x86-64-v2 (Includes POPCNT/SSE4.2)
	RUSTFLAGS="$(FLAG_GENERIC_X86)" cargo rustc --release --bin $(EXE) -- --emit link=$(EXE)-generic-x86

neon: ## Build explicitly for ARM NEON
	RUSTFLAGS="$(FLAG_NEON)" cargo rustc --release --bin $(EXE) -- --emit link=$(EXE)-neon

generic-arm: ## Build explicitly for generic ARM without NEON
	RUSTFLAGS="$(FLAG_GENERIC_ARM)" cargo rustc --release --bin $(EXE) -- --emit link=$(EXE)-generic-arm

win-avx512: ## Build static Windows .exe for AVX-512 (x86-64-v4)
	RUSTFLAGS="$(FLAG_AVX512) $(WIN_FLAGS)" cargo rustc --release --target $(WIN_TARGET) --bin $(EXE) -- --emit link=$(EXE)-win-avx512.exe

win-avx2: ## Build static Windows .exe for AVX2 (x86-64-v3)
	RUSTFLAGS="$(FLAG_AVX2) $(WIN_FLAGS)" cargo rustc --release --target $(WIN_TARGET) --bin $(EXE) -- --emit link=$(EXE)-win-avx2.exe

win-generic-x86: ## Build static Windows .exe for x86-64-v2 (POPCNT/SSE4.2)
	RUSTFLAGS="$(FLAG_GENERIC_X86) $(WIN_FLAGS)" cargo rustc --release --target $(WIN_TARGET) --bin $(EXE) -- --emit link=$(EXE)-win-generic-x86.exe

win-all: win-avx512 win-avx2 win-generic-x86 ## Build all Windows release binaries

release: avx512 avx2 generic-x86 win-all ## Build all Linux and Windows x86_64 release binaries

spsa: ## Build with tunable search parameters exposed as UCI options (SPSA)
	RUSTFLAGS="$(BEST_FLAG)" cargo rustc --release --features spsa --bin $(EXE) -- --emit link=$(EXE)-spsa

LLVM_PROFDATA := $(shell rustc --print sysroot)/lib/rustlib/$(TARGET)/bin/llvm-profdata
PGO_DIR       := $(CURDIR)/target/pgo-profiles
PGO_INST_FLAG := -C target-cpu=x86-64-v3 -C target-feature=+avx2,+bmi2,+popcnt

LLVM_PROFDATA := $(shell rustc --print sysroot)/lib/rustlib/$(TARGET)/bin/llvm-profdata
PGO_DIR       := $(CURDIR)/target/pgo-profiles

pgo: ## Auto-detect CPU and run a clean PGO build with zero hash mismatches
	@rm -rf "$(PGO_DIR)" && mkdir -p "$(PGO_DIR)"
	@echo "1/3 Instrumenting $(EXE) for $(BEST_TARGET)..."
	RUSTFLAGS="$(subst -C strip=symbols,,$(BEST_FLAG)) -C profile-generate=$(PGO_DIR)" \
		cargo rustc --release --bin $(EXE) -- --emit link=$(EXE)-pgo-inst
	@echo "2/3 Running bench to collect profile..."
	./$(EXE)-pgo-inst bench > /dev/null
	@$(LLVM_PROFDATA) merge -o "$(PGO_DIR)/merged.profdata" "$(PGO_DIR)"
	@echo "3/3 Building PGO-optimized $(EXE)-pgo-$(BEST_TARGET)..."
	RUSTFLAGS="$(BEST_FLAG) -C profile-use=$(PGO_DIR)/merged.profdata -C llvm-args=-pgo-warn-missing-function" \
		cargo rustc --release --bin $(EXE) -- --emit link=$(EXE)-pgo-$(BEST_TARGET)
	@rm -f "$(EXE)-pgo-inst"

clean: ## Clean build artifacts
	cargo clean
	rm -f $(EXE)-native $(EXE)-avx512 $(EXE)-avx2 $(EXE)-neon $(EXE)-generic* $(EXE)-pgo-* $(EXE)-spsa $(EXE)-win-*.exe

help: ## Show this help message
	@awk 'BEGIN {FS = ":.*##"} /^[a-zA-Z0-9_-]+:.*?##/ { \
		printf "  %-17s %s\n", $$1, $$2 \
	}' $(MAKEFILE_LIST)
