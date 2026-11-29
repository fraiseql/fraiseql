package main

import (
	"context"
	"errors"
	"fmt"
	"regexp"
	"strings"
	"sync"

	"dagger/fraiseql-ci/internal/dagger"
)

// envFlipTargetVol names the env-flip sweep's target volume (laneVolume tags it). The sweep
// builds every swept crate's test binaries with `--all-features`, which no leg builds,
// so it runs each leg's container on these and not on the leg's own volume.
const envFlipTargetVol = "fraiseql-rust-target-env-flip"

// A leg's exec always exits 0, so its whole report comes back; the runner's exit code is
// read from this line.
var envFlipLegRC = regexp.MustCompile(`(?m)^ENV-FLIP-LEG-RC=(\d+)$`)

// envFlipOneLane says why EnvFlip runs one lane: the legs' service helpers (pgService,
// kafkaService, …) are not tagged by lane, so two lanes sweeping one leg at once could be
// given one instance of a service both bind, and each lane's results would depend on
// the other's.
const envFlipOneLane = "lanes must be 1: the legs' services are not isolated by lane, " +
	"so two lanes could share one database or broker"

// envFlipLeg is the form of a leg name the runner lists, checked before it is used.
var envFlipLeg = regexp.MustCompile(`(?m)^leg ([A-Za-z]\w*)$`)

// EnvFlip runs each test binary under the variable sets its own tests apply and fails
// on every test whose outcome changes (tools/run-env-flip.py, #2923). A test that reads a
// variable a sibling sets through temp_env, outside the lock, flips here whatever the
// scheduling, which is how six such tests were found that no static check could see.
//
// A binary is swept in the container of each leg that runs it: the leg's own
// `<leg>Container`, with its base, services, files and variables, on this sweep's target
// volume. tools/check-leg-containers.py holds every leg to building its container
// there, so nothing a leg binds is missing here. The sweep asks the runner which legs the
// binaries need and sweeps them one after another on its one volume. Every leg runs to its end even when
// another fails, and the report names each one's failure lines and runtime, and the
// lane's target volume size.
//
// One lane only: `lanes` other than 1 is refused (envFlipOneLane says why).
func (m *FraiseqlCi) EnvFlip(
	ctx context.Context,
	// +ignore=["target", "**/target", ".git"]
	source *dagger.Directory,
	// Must be 1; any other value is refused (envFlipOneLane says why).
	// +optional
	// +default=1
	lanes int,
) (string, error) {
	if lanes != 1 {
		return "", fmt.Errorf("%s; got %d", envFlipOneLane, lanes)
	}

	results := make([]envFlipLaneResult, lanes)
	var wg sync.WaitGroup
	for lane := 1; lane <= lanes; lane++ {
		wg.Add(1)
		go func(lane int) {
			defer wg.Done()
			results[lane-1] = m.envFlipLane(ctx, source, lane, lanes)
		}(lane)
	}
	wg.Wait()

	var report strings.Builder
	var failed []string
	for i, result := range results {
		fmt.Fprintf(&report, "\n===== env flip, lane %d/%d =====\n%s\n", i+1, lanes, result.report)
		failed = append(failed, result.failed...)
	}
	if len(failed) > 0 {
		fmt.Fprintf(&report, "\nenv-flip FAILED: %s\n", strings.Join(failed, ", "))
		return "", errors.New(report.String())
	}
	fmt.Fprintf(&report, "\nenv-flip OK: no test changed outcome under a set, %d lane(s)\n", lanes)
	return report.String(), nil
}

type envFlipLaneResult struct {
	report string
	failed []string
}

// envFlipLane sweeps lane `lane` of `lanes`: the legs its binaries need, one after
// another, each in its own container on the lane's volume.
func (m *FraiseqlCi) envFlipLane(ctx context.Context, source *dagger.Directory, lane, lanes int) envFlipLaneResult {
	selection := fmt.Sprintf("--lane %d/%d", lane, lanes)
	vol := laneVolume(envFlipTargetVol, lane)
	var report strings.Builder
	var failed []string
	fail := func(what string) { failed = append(failed, fmt.Sprintf("lane %d/%d %s", lane, lanes, what)) }

	// Listing reads the source only, so it needs no leg's container.
	listing, err := m.rustBaseFor(rustMsrv).
		WithMountedDirectory("/src", source).
		WithWorkdir("/src").
		WithExec([]string{"bash", "-c", "python3 tools/run-env-flip.py --list-legs " + selection}).
		Stdout(ctx)
	if err != nil {
		fail("could not list its legs")
		fmt.Fprintf(&report, "listing the legs failed: %v\n", err)
		return envFlipLaneResult{report.String(), failed}
	}
	legs := envFlipLeg.FindAllStringSubmatch(listing, -1)
	if len(legs) == 0 {
		fail("listed no leg")
		fmt.Fprintf(&report, "the runner listed no leg:\n%s\n", listing)
		return envFlipLaneResult{report.String(), failed}
	}

	for _, match := range legs {
		leg := match[1]
		fmt.Fprintf(&report, "\n----- leg %s -----\n", leg)
		container, err := m.envFlipContainer(ctx, leg, source, lane, vol)
		if err != nil {
			fail(leg)
			fmt.Fprintf(&report, "no container: %v\n", err)
			continue
		}
		script := strings.Join([]string{
			"set -uo pipefail",
			"started=$(date +%s)",
			"python3 tools/run-env-flip.py --leg " + leg + " " + selection,
			"rc=$?",
			"echo \"leg " + leg + " ran in $(( $(date +%s) - started ))s\"",
			"echo \"ENV-FLIP-LEG-RC=${rc}\"",
		}, "\n")
		out, err := container.WithExec([]string{"bash", "-c", script}).Stdout(ctx)
		report.WriteString(out)
		rc := envFlipLegRC.FindStringSubmatch(out)
		switch {
		case err != nil:
			fail(leg)
			fmt.Fprintf(&report, "leg %s did not run: %v\n", leg, err)
		case rc == nil:
			fail(leg)
			fmt.Fprintf(&report, "leg %s printed no exit code\n", leg)
		case rc[1] != "0":
			fail(leg)
		}
	}

	size, err := m.rustBaseFor(rustMsrv).
		WithMountedCache("/vol", dag.CacheVolume(vol), dagger.ContainerWithMountedCacheOpts{
			Sharing: dagger.CacheSharingModePrivate,
		}).
		WithExec([]string{"bash", "-c", "du -sh /vol | cut -f1"}).
		Stdout(ctx)
	if err != nil {
		size = fmt.Sprintf("unknown (%v)", err)
	}
	fmt.Fprintf(&report, "\nlane %d/%d target volume: %s\n", lane, lanes, strings.TrimSpace(size))
	return envFlipLaneResult{report.String(), failed}
}

// envFlipContainer is leg `leg`'s own container on target volume `vol`. A leg missing here
// is one the runner refuses to sweep (FATAL), not one it sweeps without its container.
func (m *FraiseqlCi) envFlipContainer(
	ctx context.Context,
	leg string,
	source *dagger.Directory,
	lane int,
	vol string,
) (*dagger.Container, error) {
	switch leg {
	case "Test":
		return m.testContainer(source, rustMsrv, vol), nil
	case "integrationPostgres":
		return m.integrationPostgresContainer(source, lane, vol), nil
	case "integrationSaml":
		return m.integrationSamlContainer(source, lane, vol), nil
	case "integrationServer":
		return m.integrationServerContainer(source, lane, vol), nil
	case "integrationWire":
		return m.integrationWireContainer(source, lane, vol), nil
	case "integrationStorage":
		return m.integrationStorageContainer(source, lane, vol), nil
	case "integrationServerStorage":
		return m.integrationServerStorageContainer(source, lane, vol), nil
	case "integrationFederation":
		return m.integrationFederationContainer(ctx, source, lane, vol)
	case "integrationRedis":
		return m.integrationRedisContainer(source, lane, vol), nil
	case "integrationVault":
		return m.integrationVaultContainer(source, lane, vol), nil
	case "integrationTLS":
		return m.integrationTLSContainer(source, lane, vol), nil
	case "integrationHTTPE2e":
		return m.integrationHTTPE2eContainer(source, lane, vol), nil
	case "integrationObservers":
		return m.integrationObserversContainer(source, lane, vol), nil
	case "integrationNats":
		return m.integrationNatsContainer(source, lane, vol), nil
	}
	return nil, fmt.Errorf("no container for leg %q", leg)
}
