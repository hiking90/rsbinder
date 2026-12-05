/*
 * Copyright (C) 2016 The Android Open Source Project
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *      http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

package com.android.internal.os;

import android.os.ParcelFileDescriptor;

/**
 * The callback a `SHELL_COMMAND_TRANSACTION` carries, through which the
 * service asks the calling shell to open a file. Same wire as
 * `frameworks/base/core/java/com/android/internal/os/IShellCallback.aidl`
 * and libbinder's C++ `IShellCallback`
 * (`frameworks/native/libs/binder/IShellCallback.cpp`, android17-release):
 * three `String16`, and a reply of no-exception followed by a nullable
 * `ParcelFileDescriptor`. The reply is null when the shell refuses.
 *
 * @hide
 */
interface IShellCallback {
    @nullable ParcelFileDescriptor openFile(String path, String seLinuxContext, String mode);
}
