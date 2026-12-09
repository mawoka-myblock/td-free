import { useEffect, useState } from "preact/hooks";
import { ColorSwatch } from "../components/ColorSwatch";
import { ConfidenceBar } from "../components/ConfidenceBar";
import { Pages } from "./types";
import { ButtonLink } from "../components/ButtonLink";
import { SpoolmanSave } from "../components/SpoolmanSave";
import { MeasurementChanged } from "../api";

export function DashboardPage({ setPage }: { setPage: (page: Pages) => void }) {
	const [measurement, setMeasurement] = useState<MeasurementChanged | null>(
		import.meta.env.PROD
			? null
			: {
					td: "1.4",
					hex_color: "FFFFAC",
					buf_count: 21,
				},
	);

	useEffect(() => {
		const es = new EventSource("/events/data");

		const onMeasurementChanged = (event: MessageEvent) => {
			try {
				setMeasurement(JSON.parse(event.data));
			} catch {
				// Handles plain string payloads like: data: no_filament
				if (event.data === "no_filament") {
					setMeasurement("no_filament");
				}
			}
		};

		es.addEventListener(
			"measurement_changed",
			onMeasurementChanged as EventListener,
		);

		return () => {
			es.removeEventListener(
				"measurement_changed",
				onMeasurementChanged as EventListener,
			);
			es.close();
		};
	}, []);

	return (
		<>
			<header class="flex justify-center h-fit">
				<h1 class="font-sans text-4xl font-600 text-text tracking-tight">
					Td-Free
				</h1>
			</header>

			{/* Measurement — the hero */}
			<div class="flex flex-col items-center gap-1 py-2">
				{/*<span class="label mb-1">Td</span>*/}
				<div
					class={`font-mono font-700 leading-none transition-colors text-4xl`}
				>
					{measurement?.td ? (measurement.td ?? "—") : "No filament"}
				</div>
			</div>

			{/* Color + Confidence */}
			{measurement?.hex_color && (
				<div class="flex flex-col gap-3 items-center">
					<ColorSwatch hex={`#${measurement?.hex_color}`} />
					<ConfidenceBar sampleCount={measurement?.buf_count} />
				</div>
			)}
			{measurement &&
				measurement !== "no_filament" &&
				measurement.reliable === false && (
					<p class="text-amber-500 font-sans text-sm text-center mx-auto lg:w-2/3 w-full">
						Light is leaking past the filament, so this reading is
						not reliable. Reinsert the filament and press it down
						into the channel.
					</p>
				)}
			<SpoolmanSave
				td={
					measurement && measurement !== "no_filament"
						? measurement.td
						: undefined
				}
				color={measurement?.hex_color}
			/>
			<div class="flex justify-around">
				<ButtonLink onClick={() => setPage("settings")}>
					Settings
				</ButtonLink>
				<ButtonLink onClick={() => setPage("wifi")}>Wifi</ButtonLink>
				<ButtonLink onClick={() => setPage("calibrate")}>
					Calibrate
				</ButtonLink>
			</div>
		</>
	);
}
