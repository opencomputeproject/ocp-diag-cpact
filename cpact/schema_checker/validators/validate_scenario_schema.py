"""
Copyright (c) 2025 Open Compute Project
Licensed under the MIT License.
SPDX-License-Identifier: MIT

This source code is licensed under the MIT license found in the
LICENSE file in the root directory of this source tree.

===============================================================================
ScenarioSchemaValidator is a schema validation utility for YAML-based test scenarios.
It extends BaseSchema and provides enhanced validation features including duplicate key
detection and JSON Schema compliance checks using Draft7Validator.

Features:
- Scans YAML files for duplicate keys and reports line-level warnings.
- Loads YAML files with support for duplicate keys using ruamel.yaml.
- Validates scenario data against a provided JSON schema.
- Logs validation results with detailed error paths and messages.
- Integrates with centralized logging via TestLogger.

Classes:
    ScenarioSchemaValidator:
        Extends BaseSchema to support YAML schema validation and duplicate key detection.

Usage:
    Instantiate ScenarioSchemaValidator with a schema dictionary.
    Call `validate_schema(data_file)` to validate a YAML scenario file.
    Use `scan_duplicates()` to detect duplicate keys before parsing.
===============================================================================
"""

from typing import List
from jsonschema import Draft7Validator
from collections import defaultdict
from ruamel.yaml import YAML
import os
from cpact.utils.path_resolver import resolve_paths_in_yaml
from cpact.utils.path_guard import PathNotAllowedError, resolve_allowed_path
from cpact.schema_checker.base_schema import BaseSchema
from cpact.schema_checker.utils.case_normalizer import normalize_data, normalize_schema
from cpact.utils.custom_exception_handler import CustomExceptionHandler
from cpact.result_builder.result_builder import ResultCollector
from cpact.schema_checker import ValidationEntry, SchemaValidationResult


class ScenarioSchemaValidator(BaseSchema):
    def __init__(self, schema: dict, schema_dir: str) -> None:
        """
        Initializes the ScenarioSchemaValidator with a schema file or dictionary.
        Args:
            schema (str or dict): The schema file path or dictionary.
        Returns:
            None
        """
        super().__init__(schema, schema_dir)
        self.report: List[BaseSchema.ReportRow] = []

    def scan_duplicates(self, yaml_file: str) -> list:
        duplicates = []
        stack = [defaultdict(int)]
        indent_level = [0]

        with open(yaml_file, "r", encoding="utf-8") as file:
            for line_num, line in enumerate(file, start=1):
                stripped_line = line.strip()
                if not stripped_line or stripped_line.startswith("#"):
                    continue

                current_indent = len(line) - len(stripped_line)
                while indent_level and current_indent < indent_level[-1]:
                    stack.pop()
                    indent_level.pop()

                if stripped_line.startswith("-"):
                    stack.append(defaultdict(int))
                    indent_level.append(current_indent + 1)
                    stripped_line = stripped_line[2:].strip()

                if ":" in stripped_line:
                    key = stripped_line.split(":", 1)[0].strip()
                    if key in stack[-1]:
                        duplicates.append({"key": key, "line": line_num})
                    stack[-1][key] += 1

                    if stripped_line.endswith(":"):
                        stack.append(defaultdict(int))
                        indent_level.append(current_indent + 1)

        return duplicates

    def load_yaml_with_duplicates(self, yaml_file: str) -> dict:
        """
        Load a YAML file and check for duplicate keys.
        :param yaml_file: Path to the YAML file.
        :return: Parsed YAML data.
        """
        yaml = YAML(typ="rt")
        if hasattr(yaml, "allow_duplicate_keys"):
            yaml.allow_duplicate_keys = True
        with open(yaml_file, "r", encoding="utf-8") as file:
            return yaml.load(file)

    def validate_schema(self, data_file: str) -> None:
        """
        Validate the given data against the schema.
        :param data: Data to validate.
        :return: None
        """
        entries: list[ValidationEntry] = []
        self.logger.info(f"Validating {data_file} against scenario schema...")
        # Check the duplicate keys in the YAML file
        duplicate_warnings = self.scan_duplicates(data_file)
        for dup in duplicate_warnings:
            rc = ResultCollector.get_instance()
            entries.append(
                ValidationEntry(
                    category="Duplicate Key",
                    collateral=os.path.basename(data_file),
                    status="WARNING",
                    message=f"Duplicate key '{dup['key']}'",
                    path="",
                    line=str(dup["line"]),
                )
            )
            # rc.add_schema_validation_result(
            #     category="Duplicate Key",
            # )
        if duplicate_warnings:
            self.logger.warning("Duplicate keys found in the YAML file:")
            for warning in duplicate_warnings:
                self.logger.warning(f" * {warning}")

        # Load the YAML file with duplicate keys allowed
        try:
            data = self.load_yaml_with_duplicates(data_file)
        except Exception as e:
            CustomExceptionHandler.print_exception(e)
            self.logger.error(f"Failed to load YAML file: {e}")
            entries.append(
                ValidationEntry(
                    category="Scenario Schema",
                    collateral=os.path.basename(data_file),
                    status="FAIL",
                    message=str(e),
                )
            )
            return SchemaValidationResult(
                recipe_name=data_file,
                config_name="",
                map_file="",
                schema_version="",
                recipe_schema_valid=False,
                map_schema_valid=False,
                config_schema_valid=None,
                entries=entries,
            )
        scenario_data = data.get("test_scenario", {})
        # Validate the data against the schema (connection fields are case-insensitive)
        validator = Draft7Validator(normalize_schema(self.schema))
        errors = sorted(
            validator.iter_errors(normalize_data(data)), key=lambda e: e.path
        )
        if errors:
            for error in errors:
                path = " : ".join(str(p) for p in error.absolute_path)
                rc = ResultCollector.get_instance()
                entries.append(
                    ValidationEntry(
                        category="Scenario Schema",
                        collateral=os.path.basename(data_file),
                        status="FAIL",
                        message=error.message,
                        path=path,
                    )
                )
                self.logger.error(f" * {error.message}")
                if path:
                    self.logger.debug(f"   Path: {path}\n")
            return SchemaValidationResult(
                recipe_name=scenario_data.get("test_name", ""),
                config_name="",
                map_file=scenario_data.get("map_file", ""),
                recipe_schema_valid=False,
                map_schema_valid=False,
                config_schema_valid=None,
                schema_version=scenario_data.get("schema_version", ""),
                entries=entries,
            )
        self.logger.info("✅ Scenario Schema is valid")
        rc = ResultCollector.get_instance()
        entries.append(
            ValidationEntry(
                category="Scenario Schema",
                collateral=os.path.basename(data_file),
                status="SUCCESS",
                message="Scenario schema is valid",
            )
        )
        self.logger.info("🔍 Starting MAP Schema Validation...")

        map_valid = True
        scenario_data, _ = resolve_paths_in_yaml(scenario_data)

        if scenario_data and scenario_data.get("map_file"):
            scenario_map_file = scenario_data.get("map_file")
            scenario_dir = os.path.dirname(os.path.abspath(data_file))
            if os.path.dirname(scenario_map_file):
                resolved_map_file = scenario_map_file
            else:
                resolved_map_file = os.path.join(scenario_dir, scenario_map_file)
            try:
                resolved_map_file = resolve_allowed_path(
                    resolved_map_file, purpose="map_file", recipe_path=data_file
                )
            except PathNotAllowedError as exc:
                self.logger.error(f"❌ {exc}")
                entries.append(
                    ValidationEntry(
                        category="Map Schema",
                        collateral=os.path.basename(str(scenario_map_file)),
                        status="FAIL",
                        message=str(exc),
                    )
                )
                return SchemaValidationResult(
                    recipe_name=scenario_data.get("test_name", ""),
                    config_name="",
                    map_file=scenario_map_file,
                    schema_version=scenario_data.get("schema_version", ""),
                    recipe_schema_valid=False,
                    map_schema_valid=False,
                    config_schema_valid=None,
                    entries=entries,
                )
            self.logger.info(f"📍 Resolved map file absolute path: {resolved_map_file}")

            self.logger.info(f"map_file detected in YAML: {resolved_map_file}")
            map_valid, map_entries = self.validate_map_schema(resolved_map_file)
            entries.extend(map_entries)
            # map_res = self.validate_map_schema(resolved_map_file)
            # if not map_res:
            #     self.logger.error(f"❌ Map file validation FAILED: {resolved_map_file}")
            #     return SchemaValidationResult(
            #         recipe_schema_valid=True,
            #         map_schema_valid=False,
            #         config_schema_valid=False,
            #         metadata={"error": f"Map file validation failed: {resolved_map_file}"},
            #     )
        return SchemaValidationResult(
            recipe_name=scenario_data.get("test_name", ""),
            config_name="",
            map_file=scenario_data.get("map_file", ""),
            schema_version=scenario_data.get("schema_version", ""),
            recipe_schema_valid=(len(errors) == 0),
            map_schema_valid=map_valid,
            config_schema_valid=None,
            entries=entries,
        )

    def validate_map_schema(
        self,
        map_file_path: str,
    ) -> tuple[bool, list[ValidationEntry]]:
        """
        Validate the map JSON file against the latest map_recipe_schema_*.json.
        """
        entries: list[ValidationEntry] = []
        self.logger.info(
            f"📍 Attempting to load map file from: {os.path.abspath(map_file_path)}"
        )
        try:
            map_data = self.load_schema(map_file_path)
        except Exception as e:
            CustomExceptionHandler.print_exception(e)
            self.logger.error(f"❌ Failed to load map file '{map_file_path}': {e}")
            return False, entries
        try:
            spec_schema_dir = self.schema_dir
        except Exception as e:
            CustomExceptionHandler.print_exception(e)
            self.logger.error(f"❌ Failed to resolve schema directory: {e}")
            return False, entries

        # Find files like map_file_schema_0.7.json, map_file_schema_1.2.json
        map_schema_file = os.path.join(spec_schema_dir, "map_recipe_schema.json")
        if not map_schema_file:
            self.logger.error(f"❌ No map recipe schemas found in: {self.schema_dir}")
            return False, entries

        try:
            map_schema = self.load_schema(map_schema_file)
        except Exception as e:
            CustomExceptionHandler.print_exception(e)
            self.logger.error(f"❌ Failed to load map schema '{map_schema_file}': {e}")
            return False, entries

        validator = Draft7Validator(map_schema)
        errors = sorted(validator.iter_errors(map_data), key=lambda e: e.path)

        if not errors:
            self.logger.info("✅ Map Schema is valid")
            entries.append(
                ValidationEntry(
                    category="Map Schema",
                    collateral=os.path.basename(map_file_path),
                    status="SUCCESS",
                    message="Map schema is valid",
                )
            )
            return True, entries

        self.logger.error(f"❌ Map Schema validation FAILED: {map_file_path}")
        for error in errors:
            path = " : ".join(str(p) for p in error.absolute_path)
            entries.append(
                ValidationEntry(
                    category="Map Schema",
                    collateral=os.path.basename(map_file_path),
                    status="ERROR",
                    message=error.message,
                    path=path,
                )
            )
            if path:
                self.logger.debug(f"   Path: {path}\n")

        return False, entries
